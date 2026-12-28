//! The account's extra-usage spend (`usage-spend`): fetched from the usage endpoint, kept in one
//! cache every core shares, and sent to the harness as a figure changes.
//!
//! - **The call:** `GET https://api.anthropic.com/api/oauth/usage` through `/usr/bin/curl`, made out
//!   here (never inside the seatbelt), with the token read from Claude Code's login. The URL and the
//!   headers go to curl **on stdin** (`-K -`), a curl config, never in its arguments or environment, and
//!   curl's environment is cleared. The token lives in memory for the one call: no file, log line,
//!   event or cache ever holds it (`token_stays_out`)
//! - **The cache,** `usage-spend.json` in the state dir (`usage-spend-<name>.json` for an account other
//!   than the default): the event's fields plus `next_after` (epoch
//!   seconds: the earliest next fetch), `backoff` (seconds, after a 429) and `refused_login` (the
//!   expiry of the login a 401 refused: no fetch until the login changes). One fetch at a time across
//!   every core of the account, under a non-blocking lock on `usage-spend.lock` (`usage-spend-<name>.lock`);
//!   a core that finds it held skips
//! - **When:** every 5 minutes while overage is in use or its status isn't `allowed`, else every 30;
//!   a 429 backs off from 5 minutes, doubling to an hour (`Retry-After` wins when longer); any other
//!   failure waits 5 minutes. A login within five minutes of expiry is left to the refresh first
//! - **The account:** each account has its own cache and lock, so cores on different accounts never
//!   overwrite one another's figures, back-off or refused login; the cache also records its account
//!   (`account`, `default` when absent), and one for another account than the core runs is ignored.
//!   The figures sent carry the account. The token is the account's own
//!   (`read_login`: its keychain service, else its `.credentials.json`)
//! - **What is sent:** the cache's figures, once at the core's start and whenever `fetched_at` or
//!   `failed_at` moves (`Watch`); a failed fetch leaves the earlier figures, marked `failed_at` and
//!   `error`. Nothing is sent until figures have been fetched

use std::fs::{OpenOptions, TryLockError};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use microprotocol::ui_events::{UsageLimits, UsageSpend};
use microprotocol_util::claude_accounts::{spend_file_for, spend_lock_file_for, DEFAULT_ACCOUNT};
use serde_json::{json, Value};

use crate::account::Acct;

pub const URL: &str = "https://api.anthropic.com/api/oauth/usage";
const BETA: &str = "oauth-2025-04-20";
pub const CURL: &str = "/usr/bin/curl";
#[cfg(test)]
const CACHE_FILE: &str = "usage-spend.json";
#[cfg(test)]
const LOCK_FILE: &str = "usage-spend.lock";

/// the cache file of `account` in `dir` (mitp's `spend_file_for`); None for an invalid account name
pub fn cache_path(dir: &Path, account: &str) -> Option<PathBuf> {
    spend_file_for(dir, account)
}

/// seconds between fetches while overage is in use, and otherwise
const FAST: i64 = 5 * 60;
const SLOW: i64 = 30 * 60;
/// the wait after a failure, and a 429's first backoff, and its ceiling
const RETRY: i64 = 5 * 60;
const BACKOFF_MAX: i64 = 60 * 60;
/// how long to wait for the refresh of a login about to expire
const LOGIN_WAIT: i64 = 60;
/// the longest `Retry-After` believed
const RETRY_AFTER_MAX: i64 = 24 * 60 * 60;

/// the cache: the last figures and when to fetch next
#[derive(Debug, Clone, PartialEq)]
pub struct Cache {
    /// the account the figures are for
    pub account: String,
    pub spend: Option<UsageSpend>,
    /// the account's windows (`five_hour`, `seven_day`) from the same body, tagged with the account
    pub limits: Option<UsageLimits>,
    pub next_after: i64,
    pub backoff: i64,
    pub refused_login: Option<i64>,
}

impl Default for Cache {
    fn default() -> Cache {
        Cache { account: DEFAULT_ACCOUNT.to_string(), spend: None, limits: None, next_after: 0, backoff: 0, refused_login: None }
    }
}

impl Cache {
    /// the cache at `path`, for the account `account`: one for another account is ignored (an empty
    /// cache: fetch now)
    pub fn load_for(path: &Path, account: &str) -> Cache {
        let cache = Cache::load(path);
        if cache.account == account {
            cache
        } else {
            Cache { account: account.to_string(), ..Cache::default() }
        }
    }

    /// the cache at `path`, whatever its account; an absent or unreadable file is an empty cache (fetch now)
    pub fn load(path: &Path) -> Cache {
        let Some(value) = std::fs::read_to_string(path).ok().and_then(|t| serde_json::from_str::<Value>(&t).ok()) else {
            return Cache::default();
        };
        Cache {
            account: value["account"].as_str().unwrap_or(DEFAULT_ACCOUNT).to_string(),
            spend: serde_json::from_value(value.clone()).ok(),
            limits: serde_json::from_value(value["limits"].clone()).ok(),
            next_after: value["next_after"].as_i64().unwrap_or(0),
            backoff: value["backoff"].as_i64().unwrap_or(0),
            refused_login: value["refused_login"].as_i64(),
        }
    }

    fn to_json(&self) -> Value {
        let mut value = self.spend.as_ref().and_then(|s| serde_json::to_value(s).ok()).unwrap_or_else(|| json!({}));
        value["account"] = json!(self.account);
        if let Some(limits) = self.limits.as_ref().and_then(|l| serde_json::to_value(l).ok()) {
            value["limits"] = limits;
        }
        value["next_after"] = json!(self.next_after);
        value["backoff"] = json!(self.backoff);
        if let Some(expiry) = self.refused_login {
            value["refused_login"] = json!(expiry);
        }
        value
    }

    /// write it through a temporary file and a rename, so a reader never sees half of it
    pub fn save(&self, path: &Path) -> std::io::Result<()> {
        let temp = path.with_extension(format!("json.{}.tmp", std::process::id()));
        std::fs::write(&temp, microprotocol_util::pyfmt::dumps(&self.to_json()))?;
        std::fs::rename(&temp, path).inspect_err(|_| {
            let _ = std::fs::remove_file(&temp);
        })
    }

    pub fn due(&self, now: i64) -> bool {
        now >= self.next_after
    }

    /// what moves when a figure is sent
    fn stamp(&self) -> Option<(i64, Option<i64>)> {
        self.spend.as_ref().map(|s| (s.fetched_at, s.failed_at))
    }
}

/// the fields of Claude's login a fetch uses; the token is never printed (no `Debug`)
struct Login {
    token: String,
    expires_at: Option<i64>,
}

/// whether a string may be a token in a curl config line: printable ASCII only, so a token
/// can never carry a line break (and with it another config option) into curl's stdin
fn token_ok(token: &str) -> bool {
    !token.is_empty() && token.bytes().all(|b| (0x21..=0x7e).contains(&b))
}

fn login_of(text: &str) -> Option<Login> {
    let oauth = &serde_json::from_str::<Value>(text.trim()).ok()?["claudeAiOauth"];
    let token = oauth["accessToken"].as_str().filter(|t| token_ok(t))?.to_string();
    Some(Login { token, expires_at: oauth["expiresAt"].as_i64() })
}

/// the account's login as text, read outside the cage: from `file` (for tests), else from the
/// account's keychain service, else from its `.credentials.json`
pub fn read_login(file: Option<&Path>, account: &Acct) -> Option<String> {
    if let Some(file) = file {
        return std::fs::read_to_string(file).ok();
    }
    keychain_login(&account.keychain_service()).or_else(|| std::fs::read_to_string(account.credentials_file()).ok())
}

/// the text of the keychain entry of `service`, if there is one
fn keychain_login(service: &str) -> Option<String> {
    let out = Command::new("security").args(["find-generic-password", "-s", service, "-w"])
        .stdin(Stdio::null()).stderr(Stdio::null()).output().ok()?;
    if !out.status.success() {
        return None;
    }
    String::from_utf8(out.stdout).ok()
}

/// the curl config that makes the call: it is all curl is told, on its stdin
fn curl_config(token: &str) -> String {
    let quoted = |s: &str| format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\\\""));
    format!("url = {}\nheader = {}\nheader = {}\n", quoted(URL), quoted(&format!("Authorization: Bearer {token}")),
            quoted(&format!("anthropic-beta: {BETA}")))
}

/// what the endpoint answered
#[derive(Debug, PartialEq)]
struct Response {
    status: u16,
    retry_after: Option<i64>,
    body: String,
}

/// why there is no answer
#[derive(Debug, PartialEq)]
enum NoAnswer {
    /// curl failed to run, or failed (its exit code, when it ran)
    Curl(Option<i32>),
    /// curl's output was not an HTTP response
    Garbled,
}

/// curl's stdout (`-D -`: the response headers, a blank line, then the body) as a response; an
/// interim block (a `100`, or a proxy's `200 Connection established`) before the real one is skipped
fn parse_response(output: &str) -> Option<Response> {
    let mut rest = output;
    let mut head = None;
    while rest.starts_with("HTTP/") {
        let (block, after) = rest.split_once("\r\n\r\n").or_else(|| rest.split_once("\n\n"))?;
        head = Some(block);
        rest = after;
    }
    let head = head?;
    let mut lines = head.lines();
    let status = lines.next()?.split_whitespace().nth(1)?.parse().ok()?;
    let retry_after = lines.filter_map(|l| l.split_once(':'))
        .find(|(name, _)| name.trim().eq_ignore_ascii_case("retry-after"))
        .and_then(|(_, value)| value.trim().parse::<i64>().ok());
    Some(Response { status, retry_after, body: rest.to_string() })
}

/// make the call
fn fetch(curl: &str, token: &str) -> Result<Response, NoAnswer> {
    let mut cmd = Command::new(curl);
    // a cleared environment: no proxy, no curl settings, nothing the token could ride in
    cmd.env_clear().env("PATH", "/usr/bin:/bin").env("LC_ALL", "C")
        .args(["-q", "-sS", "--max-time", "10", "-D", "-", "-K", "-"])
        .stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null());
    let mut child = cmd.spawn().map_err(|_| NoAnswer::Curl(None))?;
    if let Some(mut stdin) = child.stdin.take() {
        // curl may exit before reading it all: that shows in its status
        let _ = stdin.write_all(curl_config(token).as_bytes());
    }
    let out = child.wait_with_output().map_err(|_| NoAnswer::Curl(None))?;
    if !out.status.success() {
        return Err(NoAnswer::Curl(out.status.code()));
    }
    parse_response(&String::from_utf8_lossy(&out.stdout)).ok_or(NoAnswer::Garbled)
}

/// what a fetch came to, for the session log (never more than this)
#[derive(Debug, PartialEq)]
pub struct Outcome {
    pub status: Option<u16>,
    pub curl_exit: Option<i32>,
    pub error: Option<&'static str>,
}

/// fold an answer into the cache: new figures on a 200, else the old ones marked as failed, and
/// when to try again
fn apply(cache: &mut Cache, answer: Result<Response, NoAnswer>, now: i64, fast: bool, login: &Login) -> Outcome {
    let mut outcome = Outcome { status: None, curl_exit: None, error: None };
    let error = match answer {
        Err(NoAnswer::Curl(code)) => {
            outcome.curl_exit = code;
            "network"
        }
        Err(NoAnswer::Garbled) => "bad-response",
        Ok(response) => {
            outcome.status = Some(response.status);
            match response.status {
                200 => {
                    let body = serde_json::from_str::<Value>(&response.body).ok();
                    let spend = body.as_ref().and_then(|body| UsageSpend::from_oauth_usage(body, now));
                    let limits = body.as_ref().and_then(|body| UsageLimits::from_oauth_usage(body, now));
                    if spend.is_some() || limits.is_some() {
                        if let Some(mut spend) = spend {
                            spend.account = Some(cache.account.clone());
                            cache.spend = Some(spend);
                        }
                        if let Some(mut limits) = limits {
                            limits.account = Some(cache.account.clone());
                            cache.limits = Some(limits);
                        }
                        cache.backoff = 0;
                        cache.refused_login = None;
                        cache.next_after = now + if fast { FAST } else { SLOW };
                        return outcome;
                    }
                    "bad-response"
                }
                401 => {
                    cache.refused_login = login.expires_at;
                    "unauthorised"
                }
                429 => {
                    cache.backoff = (cache.backoff * 2).clamp(RETRY, BACKOFF_MAX);
                    let wait = cache.backoff.max(response.retry_after.unwrap_or(0).min(RETRY_AFTER_MAX));
                    cache.next_after = now + wait;
                    cache.spend = cache.spend.take().map(|s| s.failed(now, "rate-limited"));
                    outcome.error = Some("rate-limited");
                    return outcome;
                }
                500..=599 => "network",
                _ => "bad-response",
            }
        }
    };
    cache.next_after = now + RETRY;
    cache.spend = cache.spend.take().map(|s| s.failed(now, error));
    outcome.error = Some(error);
    outcome
}

/// one pass of the fetch: under the lock, when a fetch is due and the login can be used. None when
/// there was nothing to do (another core holds the lock, nothing is due, the login is unusable, or
/// one a 401 refused is unchanged); else what it came to, and the cache as it now is
#[cfg(test)]
pub fn refresh(dir: &Path, curl: &str, account: &str, login: &dyn Fn() -> Option<String>, fast: bool, now: i64)
               -> Option<(Outcome, Cache)> {
    refresh_with(dir, curl, account, login, fast, false, now)
}

/// `refresh`, with `force` to fetch even when the cache says it is not yet due (still one at a time under
/// the lock, not with a login that cannot be used, and never during a 429's back-off)
pub fn refresh_with(dir: &Path, curl: &str, account: &str, login: &dyn Fn() -> Option<String>, fast: bool, force: bool, now: i64)
                    -> Option<(Outcome, Cache)> {
    std::fs::create_dir_all(dir).ok()?;
    let lock = OpenOptions::new().create(true).truncate(false).write(true).open(spend_lock_file_for(dir, account)?).ok()?;
    match lock.try_lock() {
        Ok(()) => {}
        Err(TryLockError::WouldBlock | TryLockError::Error(_)) => return None,
    }
    let path = cache_path(dir, account)?;
    let mut cache = Cache::load_for(&path, account);
    // a force skips the wait of an ordinary schedule, never a 429's back-off
    if !cache.due(now) && !(force && cache.backoff == 0) {
        return None;
    }
    // without a fetch the wait still moves, so a login that can't be used is not looked up at every event
    let defer = |cache: &mut Cache, secs: i64| {
        cache.next_after = now + secs;
        let _ = cache.save(&path);
    };
    let Some(login) = login().as_deref().and_then(login_of) else {
        defer(&mut cache, RETRY);
        return None;
    };
    // inside Claude's refresh window the refresh goes first, and this waits for the new login
    if login.expires_at.is_some_and(|e| e - now * 1000 < crate::REFRESH_AHEAD_MS) {
        defer(&mut cache, LOGIN_WAIT);
        return None;
    }
    if cache.refused_login.is_some() && cache.refused_login == login.expires_at {
        defer(&mut cache, RETRY);
        return None;
    }
    let outcome = apply(&mut cache, fetch(curl, &login.token), now, fast, &login);
    drop(login);
    let _ = cache.save(&path);
    drop(lock);
    Some((outcome, cache))
}

/// whether Claude's last `rate_limit_event` says extra usage is in use or not simply allowed
pub fn overage_active(info: &Value) -> bool {
    info["isUsingOverage"] == true || info["overageStatus"].as_str().is_some_and(|s| s != "allowed")
}

/// a core's view of the spend: what it has sent, and whether a fetch of its own is running
pub struct Watch {
    dir: PathBuf,
    curl: String,
    login_file: Option<PathBuf>,
    /// the account this core runs: whose figures it fetches and sends
    account: Acct,
    sent: Option<(i64, Option<i64>)>,
    /// `observed_at` of the windows last sent
    sent_limits: Option<i64>,
    busy: Arc<AtomicBool>,
    fast: Arc<AtomicBool>,
    /// the next fetch goes whether or not it is due: set when the core moves to another account
    force: Arc<AtomicBool>,
}

impl Watch {
    pub fn new(dir: PathBuf, curl: Option<String>, login_file: Option<PathBuf>, account: Acct) -> Watch {
        Watch { dir, curl: curl.unwrap_or_else(|| CURL.into()), login_file, account, sent: None, sent_limits: None, busy: Arc::default(),
                fast: Arc::default(), force: Arc::default() }
    }

    /// the core now runs `account`: that account's figures are sent afresh, and its own cache decides
    /// when its fetch is due
    pub fn set_account(&mut self, account: Acct) {
        if self.account != account {
            self.account = account;
            self.sent = None;
            self.sent_limits = None;
        }
    }

    /// the account record now says `active`: when that is not the account this core's watch is on, move to
    /// it and make the next fetch go at once (the figures it has are as old as its last turn); true when it moved
    pub fn follow(&mut self, active: Acct) -> bool {
        if self.account == active {
            return false;
        }
        self.set_account(active);
        self.force.store(true, Ordering::SeqCst);
        true
    }

    /// a forced fetch is waiting (the last one could not start: another of this core's was running)
    pub fn forced(&self) -> bool {
        self.force.load(Ordering::SeqCst)
    }

    /// Claude's last `rate_limit_event` info: how soon the next fetch is
    pub fn note_rate_limit(&self, info: &Value) {
        self.fast.store(overage_active(info), Ordering::Relaxed);
    }

    /// the cache's figures, when they are not what this core last sent
    pub fn news(&mut self) -> Option<UsageSpend> {
        let cache = Cache::load_for(&cache_path(&self.dir, &self.account.name)?, &self.account.name);
        let stamp = cache.stamp()?;
        (self.sent != Some(stamp)).then(|| {
            self.sent = Some(stamp);
            cache.spend
        })?
    }

    /// the cache's windows, when they are not what this core last sent: tagged with the account
    pub fn limits_news(&mut self) -> Option<UsageLimits> {
        let cache = Cache::load_for(&cache_path(&self.dir, &self.account.name)?, &self.account.name);
        let mut limits = cache.limits?;
        (self.sent_limits != Some(limits.observed_at)).then(|| {
            self.sent_limits = Some(limits.observed_at);
            limits.account = Some(self.account.tag());
            limits
        })
    }

    /// start a fetch if one is due and none of this core's is running; `done` runs when it ends
    /// (to look at the cache again), on the fetch's thread, with what it came to and the milliseconds it took
    pub fn start(&self, done: impl FnOnce(Option<(Outcome, Cache)>, u64) + Send + 'static) {
        let now = crate::epoch_now();
        let Some(path) = cache_path(&self.dir, &self.account.name) else { return };
        let force = self.force.load(Ordering::SeqCst);
        if !(force || Cache::load_for(&path, &self.account.name).due(now)) || self.busy.swap(true, Ordering::SeqCst) {
            return;
        }
        self.force.store(false, Ordering::SeqCst);
        let (dir, curl, login_file, account) = (self.dir.clone(), self.curl.clone(), self.login_file.clone(), self.account.clone());
        let (busy, fast) = (self.busy.clone(), self.fast.clone());
        std::thread::spawn(move || {
            let began = std::time::Instant::now();
            let result = refresh_with(&dir, &curl, &account.name, &|| read_login(login_file.as_deref(), &account), fast.load(Ordering::Relaxed), force, now);
            let ms = u64::try_from(began.elapsed().as_millis()).unwrap_or(u64::MAX);
            busy.store(false, Ordering::SeqCst);
            done(result, ms);
        });
    }
}

/// the session log's line for a fetch: the status and the decoded figures, nothing of the request
/// or of curl's output
pub fn log_entry(outcome: &Outcome, cache: &Cache, ms: u64) -> Value {
    json!({"status": outcome.status, "curl-exit": outcome.curl_exit, "error": outcome.error, "ms": ms,
           "spend": cache.spend, "next-after": cache.next_after, "backoff": cache.backoff})
}

#[cfg(test)]
mod tests {
    use super::*;

    const MARKER: &str = "sk-ant-oat01-MARKERTOKEN0123456789";

    fn login_json(token: &str, expires_at: i64) -> String {
        json!({"claudeAiOauth": {"accessToken": token, "refreshToken": "REFRESH-MARKER", "expiresAt": expires_at}}).to_string()
    }

    fn far() -> i64 {
        (crate::epoch_now() + 24 * 3600) * 1000
    }

    const BODY: &str = r#"{"five_hour": {"utilization": 3}, "spend": {"enabled": true,
        "used": {"amount_minor": 541, "currency": "USD", "exponent": 2},
        "limit": {"amount_minor": 2000, "currency": "USD", "exponent": 2}, "severity": "normal"}}"#;

    fn http(status: u16, headers: &str, body: &str) -> String {
        format!("HTTP/2 {status}\r\ncontent-type: application/json\r\n{headers}\r\n{body}")
    }

    /// a fake curl: records its arguments, its whole environment and its stdin beside itself, then
    /// answers with `answer` (a file's content) and exits `exit`
    struct Fake {
        dir: tempfile::TempDir,
    }

    impl Fake {
        fn new(answer: &str, exit: i32) -> Fake {
            use std::os::unix::fs::PermissionsExt;
            let dir = tempfile::tempdir().unwrap();
            std::fs::write(dir.path().join("answer"), answer).unwrap();
            let script = format!("#!/bin/sh\nd=\"$(dirname \"$0\")\"\nprintf '%s\\n' \"$@\" > \"$d/argv\"\n/usr/bin/env > \"$d/env\"\n\
                                  /bin/cat > \"$d/stdin\"\n/bin/cat \"$d/answer\"\nexit {exit}\n");
            let path = dir.path().join("curl");
            std::fs::write(&path, script).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
            Fake { dir }
        }

        fn curl(&self) -> String {
            self.dir.path().join("curl").to_string_lossy().into_owned()
        }

        fn recorded(&self, name: &str) -> String {
            std::fs::read_to_string(self.dir.path().join(name)).unwrap_or_default()
        }
    }

    fn state() -> tempfile::TempDir {
        tempfile::tempdir().unwrap()
    }

    fn run(dir: &Path, fake: &Fake, login: &str, fast: bool, now: i64) -> Option<(Outcome, Cache)> {
        let login = login.to_string();
        refresh(dir, &fake.curl(), "default", &move || Some(login.clone()), fast, now)
    }

    fn default_acct() -> Acct {
        Acct::default_in(Path::new("/h"))
    }

    /// every file under `dir`, as text
    fn files_under(dir: &Path) -> Vec<(PathBuf, String)> {
        let mut found = Vec::new();
        for entry in std::fs::read_dir(dir).unwrap().flatten() {
            let path = entry.path();
            if path.is_dir() {
                found.extend(files_under(&path));
            } else {
                found.push((path.clone(), String::from_utf8_lossy(&std::fs::read(&path).unwrap()).into_owned()));
            }
        }
        found
    }

    #[test]
    fn token_stays_out() {
        let fake = Fake::new(&http(200, "", BODY), 0);
        let dir = state();
        let now = crate::epoch_now();
        let (outcome, cache) = run(dir.path(), &fake, &login_json(MARKER, far()), true, now).unwrap();
        assert_eq!(outcome, Outcome { status: Some(200), curl_exit: None, error: None });

        // the marker reaches curl on its stdin, and nowhere else it can be seen
        assert!(fake.recorded("stdin").contains(&format!("Authorization: Bearer {MARKER}")));
        assert!(fake.recorded("stdin").contains(&format!("url = \"{URL}\"")));
        assert!(fake.recorded("stdin").contains("anthropic-beta: oauth-2025-04-20"));
        assert!(!fake.recorded("argv").contains("MARKER"), "in the arguments: {}", fake.recorded("argv"));
        assert!(!fake.recorded("env").contains("MARKER"), "in the environment");
        assert_eq!(fake.recorded("argv").lines().collect::<Vec<_>>(), ["-q", "-sS", "--max-time", "10", "-D", "-", "-K", "-"]);
        // curl's environment is cleared of everything but its path and locale
        let env: Vec<String> = fake.recorded("env").lines().map(String::from).collect();
        assert!(env.iter().all(|l| l.starts_with("PATH=") || l.starts_with("LC_ALL=") || l.starts_with("PWD=") || l.starts_with("SHLVL=")
                                   || l.starts_with("_=")), "{env:?}");

        // not the cache, the log line, the event, nor any file the run wrote beside the fake's own record
        let event = serde_json::to_string(&cache.spend).unwrap();
        let log = log_entry(&outcome, &cache, 7).to_string();
        for (what, text) in [("event", event), ("log", log), ("cache", cache.to_json().to_string())] {
            assert!(!text.contains("MARKER"), "the token is in the {what}: {text}");
        }
        for (path, text) in files_under(dir.path()) {
            assert!(!text.contains("MARKER"), "the token is in {}", path.display());
        }
        assert!(!std::fs::read_to_string(dir.path().join(CACHE_FILE)).unwrap().contains("MARKER"));
    }

    #[test]
    fn token_stays_out_of_every_failure() {
        for (answer, exit) in [(http(401, "", "{}"), 0), (http(429, "retry-after: 7000\r\n", "{}"), 0), (http(503, "", "x"), 0),
                               (http(200, "", "not json"), 0), ("garbage".to_string(), 0), (String::new(), 7)] {
            let fake = Fake::new(&answer, exit);
            let dir = state();
            let (outcome, cache) = run(dir.path(), &fake, &login_json(MARKER, far()), false, 1_000).unwrap();
            assert!(outcome.error.is_some(), "{answer}");
            assert!(!log_entry(&outcome, &cache, 1).to_string().contains("MARKER"));
            for (path, text) in files_under(dir.path()) {
                assert!(!text.contains("MARKER"), "the token is in {}", path.display());
            }
            assert!(!fake.recorded("argv").contains("MARKER") && !fake.recorded("env").contains("MARKER"));
        }
    }

    #[test]
    fn a_token_that_could_add_a_config_line_is_never_sent() {
        for token in ["a\nurl = \"http://evil\"", "a b", "", "tab\tx", "é"] {
            let fake = Fake::new(&http(200, "", BODY), 0);
            assert!(run(state().path(), &fake, &login_json(token, far()), false, 1).is_none(), "{token:?}");
            assert_eq!(fake.recorded("stdin"), "", "curl ran for {token:?}");
        }
        assert_eq!(curl_config("a\"b\\c").lines().nth(1), Some("header = \"Authorization: Bearer a\\\"b\\\\c\""));
    }

    #[test]
    fn a_fetch_makes_the_figures_and_schedules_the_next() {
        let fake = Fake::new(&http(200, "", BODY), 0);
        let dir = state();
        let (_, cache) = run(dir.path(), &fake, &login_json(MARKER, far()), true, 1_000).unwrap();
        let spend = cache.spend.clone().unwrap();
        assert_eq!((spend.fetched_at, spend.enabled, spend.capped, spend.severity.as_deref()), (1_000, Some(true), Some(true), Some("normal")));
        assert_eq!((spend.used.unwrap().display(), spend.limit.unwrap().display()), ("US$5.41".into(), "US$20.00".into()));
        assert_eq!((cache.next_after, cache.backoff), (1_000 + FAST, 0));
        // the file holds the event's fields and the two keys; UsageSpend reads it as it is
        let saved: Value = serde_json::from_str(&std::fs::read_to_string(dir.path().join(CACHE_FILE)).unwrap()).unwrap();
        assert_eq!((saved["fetched_at"].clone(), saved["next_after"].clone(), saved["backoff"].clone()),
                   (json!(1_000), json!(1_000 + FAST), json!(0)));
        assert_eq!(serde_json::from_value::<UsageSpend>(saved).unwrap(), cache.spend.clone().unwrap());
        assert_eq!(Cache::load(&dir.path().join(CACHE_FILE)), cache);
        // not due again yet: nothing runs; due again, and not fast, it waits thirty minutes
        assert!(run(dir.path(), &fake, &login_json(MARKER, far()), true, 1_000 + FAST - 1).is_none());
        let (_, again) = run(dir.path(), &fake, &login_json(MARKER, far()), false, 1_000 + FAST).unwrap();
        assert_eq!(again.next_after, 1_000 + FAST + SLOW);
    }

    #[test]
    fn a_429_backs_off_up_to_an_hour_and_retry_after_wins_when_longer() {
        let fake = Fake::new(&http(429, "", "{}"), 0);
        let dir = state();
        let login = login_json(MARKER, far());
        let mut now = 1_000;
        let mut waits = Vec::new();
        for _ in 0..6 {
            let (outcome, cache) = run(dir.path(), &fake, &login, true, now).unwrap();
            assert_eq!(outcome.error, Some("rate-limited"));
            waits.push((cache.backoff, cache.next_after - now));
            now = cache.next_after;
        }
        assert_eq!(waits, [(300, 300), (600, 600), (1200, 1200), (2400, 2400), (3600, 3600), (3600, 3600)]);
        let long = Fake::new(&http(429, "Retry-After: 5400\r\n", "{}"), 0);
        let (_, cache) = run(dir.path(), &long, &login, true, now).unwrap();
        assert_eq!((cache.backoff, cache.next_after - now), (3600, 5400));
        // a 200 resets it
        let ok = Fake::new(&http(200, "", BODY), 0);
        let (_, cache) = run(dir.path(), &ok, &login, true, cache.next_after).unwrap();
        assert_eq!(cache.backoff, 0);
        // a Retry-After of years is not believed
        let absurd = Fake::new(&http(429, "retry-after: 99999999\r\n", "{}"), 0);
        let (_, cache) = run(state().path(), &absurd, &login, true, 0).unwrap();
        assert_eq!(cache.next_after, RETRY_AFTER_MAX);
    }

    #[test]
    fn a_failure_keeps_the_earlier_figures_and_marks_them() {
        let dir = state();
        let login = login_json(MARKER, far());
        let (_, first) = run(dir.path(), &Fake::new(&http(200, "", BODY), 0), &login, false, 1_000).unwrap();
        for (answer, exit, error, status, curl_exit) in [(http(503, "", ""), 0, "network", Some(503), None),
                                                         (String::new(), 6, "network", None, Some(6)),
                                                         (http(200, "", "{\"nothing\": 1}"), 0, "bad-response", Some(200), None),
                                                         (http(404, "", ""), 0, "bad-response", Some(404), None),
                                                         ("junk".to_string(), 0, "bad-response", None, None),
                                                         (http(401, "", ""), 0, "unauthorised", Some(401), None)] {
            let fake = Fake::new(&answer, exit);
            let (outcome, cache) = run(dir.path(), &fake, &login, false, first.next_after).unwrap();
            assert_eq!(outcome, Outcome { status, curl_exit, error: Some(error) }, "{answer}");
            let spend = cache.spend.unwrap();
            assert_eq!((spend.fetched_at, spend.failed_at, spend.error.as_deref()), (1_000, Some(first.next_after), Some(error)));
            assert_eq!(spend.used, first.spend.as_ref().unwrap().used);
            assert_eq!(cache.next_after, first.next_after + RETRY);
            // put the first figures back for the next case
            first.save(&dir.path().join(CACHE_FILE)).unwrap();
        }
    }

    #[test]
    fn with_no_figures_a_failure_has_nothing_to_send_but_still_waits() {
        let dir = state();
        let (outcome, cache) = run(dir.path(), &Fake::new(&http(503, "", ""), 0), &login_json(MARKER, far()), false, 1_000).unwrap();
        assert_eq!((outcome.error, cache.spend.is_none(), cache.next_after), (Some("network"), true, 1_000 + RETRY));
        let mut watch = Watch::new(dir.path().to_path_buf(), None, None, default_acct());
        assert_eq!(watch.news(), None);
        assert_eq!(Cache::load(&dir.path().join(CACHE_FILE)), cache);
    }

    #[test]
    fn after_a_401_nothing_is_fetched_until_the_login_changes() {
        let dir = state();
        let stale = login_json(MARKER, far());
        let (outcome, cache) = run(dir.path(), &Fake::new(&http(401, "", ""), 0), &stale, true, 1_000).unwrap();
        assert_eq!((outcome.error, cache.refused_login.is_some()), (Some("unauthorised"), true));
        let fake = Fake::new(&http(200, "", BODY), 0);
        let later = cache.next_after + 10_000;
        assert!(run(dir.path(), &fake, &stale, true, later).is_none());
        assert_eq!(fake.recorded("stdin"), "", "curl ran for the login a 401 refused");
        assert_eq!(Cache::load(&dir.path().join(CACHE_FILE)).next_after, later + RETRY); // looked at again later, not at every event
        let renewed = login_json("NEW-TOKEN", far() + 3_600_000);
        let (outcome, cache) = run(dir.path(), &fake, &renewed, true, later + RETRY).unwrap();
        assert_eq!((outcome.error, cache.refused_login, cache.spend.is_some()), (None, None, true));
    }

    #[test]
    fn a_login_about_to_expire_is_left_to_the_refresh() {
        let now = 1_000_000;
        let fake = Fake::new(&http(200, "", BODY), 0);
        for expires in [now * 1000 + 4 * 60 * 1000, now * 1000 - 1000] {
            let dir = state();
            assert!(run(dir.path(), &fake, &login_json(MARKER, expires), true, now).is_none());
            assert_eq!(Cache::load(&dir.path().join(CACHE_FILE)).next_after, now + LOGIN_WAIT);
        }
        assert_eq!(fake.recorded("stdin"), "");
        assert!(run(state().path(), &fake, &login_json(MARKER, now * 1000 + 6 * 60 * 1000), true, now).is_some());
        // a login with no expiry is used
        let bare = json!({"claudeAiOauth": {"accessToken": MARKER}}).to_string();
        assert!(run(state().path(), &fake, &bare, true, now).is_some());
    }

    #[test]
    fn an_unusable_login_or_a_missing_curl_changes_nothing() {
        let dir = state();
        let fake = Fake::new(&http(200, "", BODY), 0);
        for text in [None, Some("not json".to_string()), Some("{}".to_string()), Some(json!({"claudeAiOauth": {}}).to_string())] {
            let text2 = text.clone();
            assert!(refresh(dir.path(), &fake.curl(), "default", &move || text2.clone(), true, 1).is_none(), "{text:?}");
            // no figures, no curl, and the next look is later
            assert_eq!(Cache::load(&dir.path().join(CACHE_FILE)), Cache { next_after: 1 + RETRY, ..Cache::default() });
            std::fs::remove_file(dir.path().join(CACHE_FILE)).unwrap();
        }
        assert_eq!(fake.recorded("stdin"), "");
        let (outcome, cache) = refresh(dir.path(), "/nonexistent/curl", "default", &|| Some(login_json(MARKER, far())), true, 1).unwrap();
        assert_eq!((outcome.curl_exit, outcome.error, cache.next_after), (None, Some("network"), 1 + RETRY));
    }

    #[test]
    fn one_fetch_at_a_time() {
        let dir = state();
        let fake = Fake::new(&http(200, "", BODY), 0);
        let held = OpenOptions::new().create(true).truncate(false).write(true).open(dir.path().join(LOCK_FILE)).unwrap();
        held.lock().unwrap();
        assert!(run(dir.path(), &fake, &login_json(MARKER, far()), true, 1).is_none());
        assert_eq!(fake.recorded("stdin"), "");
        drop(held);
        assert!(run(dir.path(), &fake, &login_json(MARKER, far()), true, 1).is_some());
        // the lock is let go after a fetch
        assert!(run(dir.path(), &fake, &login_json(MARKER, far()), true, 1 + SLOW + 1).is_some());
    }

    #[test]
    fn a_response_is_read_past_interim_blocks() {
        let direct = parse_response("HTTP/2 200 \r\nRetry-After: 12\r\nx: y\r\n\r\n{\"a\": 1}").unwrap();
        assert_eq!(direct, Response { status: 200, retry_after: Some(12), body: "{\"a\": 1}".into() });
        let proxied = parse_response("HTTP/1.1 200 Connection established\r\n\r\nHTTP/1.1 100 Continue\r\n\r\nHTTP/2 429\r\nretry-after: 9\r\n\r\nbody").unwrap();
        assert_eq!((proxied.status, proxied.retry_after, proxied.body.as_str()), (429, Some(9), "body"));
        let unparsed = parse_response("HTTP/2 503\r\nretry-after: Wed, 21 Oct 2026 07:28:00 GMT\r\n\r\n").unwrap();
        assert_eq!((unparsed.status, unparsed.retry_after), (503, None));
        for bad in ["", "no http here", "HTTP/2 200\r\nno blank line", "HTTP/2 abc\r\n\r\nx"] {
            assert_eq!(parse_response(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn overage_in_use_or_not_allowed_is_the_fast_cadence() {
        assert!(overage_active(&json!({"isUsingOverage": true, "overageStatus": "allowed"})));
        assert!(overage_active(&json!({"overageStatus": "rejected"})));
        assert!(!overage_active(&json!({"overageStatus": "allowed", "isUsingOverage": false})));
        assert!(!overage_active(&json!({"status": "allowed"})));
    }

    #[test]
    fn a_watch_sends_a_figure_once_and_again_when_it_moves() {
        let dir = state();
        let mut watch = Watch::new(dir.path().to_path_buf(), None, None, default_acct());
        assert_eq!(watch.news(), None); // no cache yet
        let (_, first) = run(dir.path(), &Fake::new(&http(200, "", BODY), 0), &login_json(MARKER, far()), true, 1_000).unwrap();
        assert_eq!(watch.news(), first.spend);
        assert_eq!(watch.news(), None); // the same figures are not sent twice
        let failed = run(dir.path(), &Fake::new(&http(503, "", ""), 0), &login_json(MARKER, far()), true, first.next_after).unwrap().1;
        assert_eq!(watch.news().and_then(|s| s.failed_at), Some(first.next_after));
        assert_eq!(watch.news(), None);
        let (_, third) = run(dir.path(), &Fake::new(&http(200, "", BODY), 0), &login_json(MARKER, far()), true, failed.next_after).unwrap();
        assert_eq!(watch.news().map(|s| (s.fetched_at, s.failed_at)), Some((failed.next_after, None)));
        assert_eq!(third.spend.unwrap().fetched_at, failed.next_after);
        // another core's later write reaches this one
        let mut other = Watch::new(dir.path().to_path_buf(), None, None, default_acct());
        assert_eq!(other.news().map(|s| s.fetched_at), Some(failed.next_after));
    }

    #[test]
    fn a_watch_fetches_on_its_own_thread_and_one_at_a_time() {
        let dir = state();
        let fake = Fake::new(&http(200, "", BODY), 0);
        let login = state();
        std::fs::write(login.path().join("login.json"), login_json(MARKER, far())).unwrap();
        let watch = Watch::new(dir.path().to_path_buf(), Some(fake.curl()), Some(login.path().join("login.json")),
                               default_acct());
        watch.note_rate_limit(&json!({"isUsingOverage": true}));
        let (tx, rx) = std::sync::mpsc::channel();
        for _ in 0..2 {
            let tx = tx.clone();
            watch.start(move |result, _| {
                tx.send(result.map(|(outcome, cache)| (outcome.status, cache.next_after - cache.spend.unwrap().fetched_at))).unwrap();
            });
        }
        // the second start found the first running or the cache fresh: one fetch only
        let first = rx.recv_timeout(std::time::Duration::from_secs(20)).unwrap();
        assert_eq!(first, Some((Some(200), FAST)));
        assert!(rx.recv_timeout(std::time::Duration::from_millis(300)).is_err());
        watch.start(|_, _| panic!("nothing is due"));
        std::thread::sleep(std::time::Duration::from_millis(100));
    }

    fn work_acct() -> Acct {
        let dir = state();
        let file = dir.path().join("claude-accounts.json");
        std::fs::write(&file, r#"{"active":"work","accounts":{"work":{"dir":"/h/.claude-work"}}}"#).unwrap();
        Acct::active_in(&file, Path::new("/h"))
    }

    #[test]
    fn the_figures_carry_the_account_they_are_for() {
        let dir = state();
        let login = login_json(MARKER, far());
        let fake = Fake::new(&http(200, "", BODY), 0);
        let (_, cache) = run(dir.path(), &fake, &login, true, 1_000).unwrap();
        assert_eq!((cache.account.as_str(), cache.spend.unwrap().account.as_deref()), ("default", Some("default")));
        let saved: Value = serde_json::from_str(&std::fs::read_to_string(dir.path().join(CACHE_FILE)).unwrap()).unwrap();
        assert_eq!(saved["account"], "default");
        // a cache with no account is the default's
        std::fs::write(dir.path().join(CACHE_FILE), r#"{"fetched_at":5,"next_after":9}"#).unwrap();
        assert_eq!(Cache::load_for(&dir.path().join(CACHE_FILE), "default").next_after, 9);
    }

    #[test]
    fn each_account_has_its_own_cache_and_lock_so_one_never_disturbs_another() {
        let dir = state();
        let login = login_json(MARKER, far());
        let fake = Fake::new(&http(200, "", BODY), 0);
        // the default's cache is backing off after a 429
        let (_, first) = run(dir.path(), &Fake::new(&http(429, "Retry-After: 100\r\n", ""), 0), &login, true, 1_000).unwrap();
        assert!(first.backoff > 0);
        // `work` is due at once, and its fetch leaves the default's file alone
        let before = std::fs::read_to_string(dir.path().join(CACHE_FILE)).unwrap();
        let l = login.clone();
        let (_, second) = refresh(dir.path(), &fake.curl(), "work", &move || Some(l.clone()), true, 1_001).unwrap();
        assert_eq!((second.account.as_str(), second.spend.unwrap().account.as_deref()), ("work", Some("work")));
        assert_eq!((second.backoff, second.refused_login), (0, None));
        assert_eq!(std::fs::read_to_string(dir.path().join(CACHE_FILE)).unwrap(), before);
        assert!(dir.path().join("usage-spend-work.json").exists() && dir.path().join("usage-spend-work.lock").exists());
        // the default's back-off still holds, and `work`'s own schedule does too
        assert!(run(dir.path(), &fake, &login, true, 1_002).is_none());
        let l = login.clone();
        assert!(refresh(dir.path(), &fake.curl(), "work", &move || Some(l.clone()), true, 1_002).is_none());
        // a lock held on one account does not stop the other's fetch
        let held = OpenOptions::new().create(true).truncate(false).write(true).open(dir.path().join("usage-spend-work.lock")).unwrap();
        held.lock().unwrap();
        assert!(run(dir.path(), &fake, &login, true, first.next_after).is_some());
        // and a cache that says it is another account's is ignored whatever its file
        std::fs::copy(dir.path().join("usage-spend-work.json"), dir.path().join("usage-spend-other.json")).unwrap();
        let other = Cache::load_for(&dir.path().join("usage-spend-other.json"), "other");
        assert_eq!((other.account.as_str(), other.spend.is_none(), other.due(0)), ("other", true, true));
        assert_eq!(cache_path(dir.path(), "default"), Some(dir.path().join("usage-spend.json")));
        assert_eq!(cache_path(dir.path(), "work"), Some(dir.path().join("usage-spend-work.json")));
        assert_eq!(cache_path(dir.path(), "bad/name"), None);
    }

    #[test]
    fn a_watch_follows_the_account_and_sends_only_its_figures() {
        let dir = state();
        let mut watch = Watch::new(dir.path().to_path_buf(), None, None, default_acct());
        run(dir.path(), &Fake::new(&http(200, "", BODY), 0), &login_json(MARKER, far()), true, 1_000).unwrap();
        assert_eq!(watch.news().and_then(|s| s.account), Some("default".to_string()));
        assert_eq!(watch.news(), None);
        // on `work` the default's figures are not its own
        watch.set_account(work_acct());
        assert_eq!(watch.news(), None);
        let l = login_json(MARKER, far());
        refresh(dir.path(), &Fake::new(&http(200, "", BODY), 0).curl(), "work", &move || Some(l.clone()), true, 1_100).unwrap();
        assert_eq!(watch.news().and_then(|s| s.account), Some("work".to_string()));
        // back to the default: its own cache is still there, and its figures go out again
        watch.set_account(default_acct());
        assert_eq!(watch.news().and_then(|s| s.account), Some("default".to_string()));
        assert_eq!(watch.news(), None);
    }

    /// the reproducing test: a watch on `default`, the record moves to `work`, and `work`'s windows go out
    /// at once, though its cache says nothing is due
    #[test]
    fn a_switch_forces_a_fetch_and_sends_the_new_accounts_windows() {
        let dir = state();
        let login = dir.path().join("login.json");
        std::fs::write(&login, login_json(MARKER, far())).unwrap();
        let fake = Fake::new(&http(200, "", BODY), 0);
        let mut watch = Watch::new(dir.path().to_path_buf(), Some(fake.curl()), Some(login.clone()), default_acct());
        // `work` fetched a moment ago, so its cache is not due
        let l = login_json(MARKER, far());
        refresh(dir.path(), &fake.curl(), "work", &move || Some(l.clone()), true, crate::epoch_now() - 60).unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        let done = |tx: &std::sync::mpsc::Sender<()>| {
            let tx = tx.clone();
            move |_: Option<(Outcome, Cache)>, _| {
                let _ = tx.send(());
            }
        };

        assert!(!watch.follow(default_acct()), "no change, no move");
        let switched = crate::epoch_now();
        assert!(watch.follow(work_acct()));
        assert!(watch.forced());
        watch.start(done(&tx));
        rx.recv_timeout(std::time::Duration::from_secs(20)).unwrap();
        assert!(!watch.forced());
        let limits = watch.limits_news().expect("the windows");
        assert_eq!(limits.account.as_deref(), Some("work"));
        assert!(limits.observed_at >= switched, "{limits:?}");
        assert_eq!(limits.windows.len(), 1);
        assert_eq!(watch.limits_news(), None);
        // nothing is forced again, and the cache's schedule rules: no fetch starts
        watch.start(done(&tx));
        assert!(rx.recv_timeout(std::time::Duration::from_millis(300)).is_err());
    }

    #[test]
    fn a_switch_never_breaks_a_429_backoff() {
        let dir = state();
        let login = dir.path().join("login.json");
        std::fs::write(&login, login_json(MARKER, far())).unwrap();
        let fake = Fake::new(&http(200, "", BODY), 0);
        // `work` is backing off after a 429
        let l = login_json(MARKER, far());
        let limited = Fake::new(&http(429, "Retry-After: 100\r\n", ""), 0);
        let now = crate::epoch_now();
        let (_, cache) = refresh(dir.path(), &limited.curl(), "work", &move || Some(l.clone()), true, now).unwrap();
        assert!(cache.backoff > 0);
        let mut watch = Watch::new(dir.path().to_path_buf(), Some(fake.curl()), Some(login), default_acct());
        assert!(watch.follow(work_acct()));
        let (tx, rx) = std::sync::mpsc::channel();
        watch.start(move |result, _| {
            let _ = tx.send(result.is_none());
        });
        // the fetch's pass ran and found nothing to do
        assert_eq!(rx.recv_timeout(std::time::Duration::from_secs(5)), Ok(true));
        assert!(!fake.dir.path().join("stdin").exists(), "curl was called");
    }

    #[test]
    fn the_login_is_the_accounts_own() {
        let work = work_acct();
        let dir = state();
        // no keychain entry under the account's service: its credentials file is the fallback
        let acct = Acct::active_in(&{
            let file = dir.path().join("claude-accounts.json");
            let config = dir.path().join(".claude-work");
            std::fs::create_dir(&config).unwrap();
            std::fs::write(config.join(".credentials.json"), login_json(MARKER, far())).unwrap();
            std::fs::write(&file, format!(r#"{{"active":"work","accounts":{{"work":{{"dir":{:?}}}}}}}"#, config.to_string_lossy())).unwrap();
            file
        }, dir.path());
        assert_eq!(acct.name, "work");
        assert!(read_login(None, &acct).is_some_and(|text| login_of(&text).is_some_and(|l| l.token == MARKER)));
        // the file given for tests wins over everything
        let fixed = dir.path().join("fixed.json");
        std::fs::write(&fixed, "fixed").unwrap();
        assert_eq!(read_login(Some(&fixed), &work).as_deref(), Some("fixed"));
    }

    /// a body with its values taken out: object keys, and for each value its type
    fn shape(value: &Value) -> Value {
        match value {
            Value::Object(map) => Value::Object(map.iter().map(|(k, v)| (k.clone(), shape(v))).collect()),
            Value::Array(items) => Value::Array(items.iter().take(1).map(shape).collect()),
            Value::String(_) => json!("string"),
            Value::Number(_) => json!("number"),
            other => other.clone(),
        }
    }

    /// the real endpoint through the real code, by hand: `cargo nextest run --run-ignored only -E
    /// 'test(outside_live_usage_spend)' --no-capture`, outside the sandbox (the keychain and the network).
    /// It prints the status, the body's shape (keys and types, no values) and the decoded figures; the
    /// token is read and used and never printed
    #[test]
    #[ignore = "needs the keychain login and the network: run by hand, outside the sandbox"]
    fn outside_live_usage_spend_fetch() {
        let login = login_of(&read_login(None, &Acct::active()).expect("the Claude Code login in the keychain")).expect("a usable login");
        let answer = fetch(CURL, &login.token);
        drop(login);
        match &answer {
            Ok(response) => {
                let body = serde_json::from_str::<Value>(&response.body).ok();
                println!("status {}, retry-after {:?}", response.status, response.retry_after);
                println!("body shape: {}", body.as_ref().map_or("not JSON".to_string(), |b| shape(b).to_string()));
                println!("decoded: {}", body.as_ref().and_then(|b| UsageSpend::from_oauth_usage(b, 0)).map_or("none".to_string(),
                         |s| serde_json::to_string(&s).unwrap()));
            }
            Err(e) => println!("no answer: {e:?}"),
        }
        let dir = state();
        let (outcome, cache) = refresh(dir.path(), CURL, &Acct::active().name, &|| read_login(None, &Acct::active()), true, crate::epoch_now())
            .expect("a fetch");
        println!("refresh: {}", log_entry(&outcome, &cache, 0));
    }
}
