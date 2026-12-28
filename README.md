# fx-microclaude

<img src="docs/images/logo.svg" alt="microagent logo" width="128">

The **claude core** of fx-microharness (MICA). It drives the Claude Code CLI on
your subscription, for personal use.

| Binary           | Crate         | Role                                                                  |
| ---------------- | ------------- | --------------------------------------------------------------------- |
| `fx-microclaude` | `microclaude` | The core: speaks the core protocol to the harness, drives `claude -p` |

The MCP relay Claude spawns inside its cage, `fx-nanomcp`, is fx-nanomcp's, in its own repo (its design is in fx-nanomcp's `docs/technical-design.md`). This repo's side of it: the harness passes the relay's path in `--relay`, the core names it as Claude's one MCP server, and the seatbelt allows Claude to run it.

fx-microharness owns the human side (the REPL, gates, conversations, config)
and spawns one core per conversation; `fx-microharness --core claude` picks
this one for new conversations. The other core is
`fx-microloop`, which calls an LLM API provider directly.

`fx-microclaude` runs one long-lived `claude -p` (stream-json both ways, no
built-in tools, no settings files, one MCP server) inside a seatbelt: the
shared core cage (`microprotocol::cage`, which also cages fx-microloop), plus
Claude's own config, the login keychain, its install, the relay, the working
dir and the temp dir (`src/sandbox.rs`). Claude's
tools come from the toolbox, through fx-nanomcp (Claude waits for them before
its first turn, and says so if they are missing; a long tool call's result
always comes back inline, never as a background task:
`CLAUDE_CODE_MCP_AUTO_BACKGROUND_MS=0`), and its only network is the
session proxy: the global config's `[toolbox]` rules must allow
`api.anthropic.com`. Replies stream: while Claude writes a text block, its
pieces go to the harness as `answer-delta` events, then the whole block as
its `answer` (a whitespace-only block sends neither). Claude runs with
`--system-prompt-snapshot off`, so a resumed
session takes the system prompt it is given, not the one it began with (an
unchanged prompt still hits the prompt cache). A session that Claude Code's
store (the active account's `projects/`, keyed by the working dir) no longer holds,
after a move or a wipe, is not resumed: the conversation starts a fresh one,
seeded from the harness's record, and a warning says so.

A conversation can move between cores. One Claude has never seen is seeded from the record with the first submission. One whose Claude session exists is resumed, and Claude is given only what it missed: the entries filed since the claude core last ran (each `session` entry names its core), as plain text ahead of the next message, marked with the provider they ran under. If another core compacted in between, that is the compaction's summary and what follows. A plain resume adds nothing. The log says `claude-seeded` or `claude-caught-up`.

The harness's environment lines for a turn (session, file, `[now: …]`, `[cwd: …]`) arrive apart from the human's text, as `submit`'s `context` (the same string is on the `user` entry, which the harness writes). The core builds the message's content with mitp's `context::user_content(text, context, origin)`, the function the agent's record uses, so the two cannot drift (`submit` carries the entry's `origin` too, omitted when the human typed the line). Claude gets one stream-json user message in one of three shapes:

- **Typed by the human, or a starter's task (`origin` absent or `agent`):** two text blocks: the human's text (with any `$$` transcripts and seed ahead of it), then the lines wrapped by `context::turn_context_text` in `<turn-context>` ... `</turn-context>`; the second block starts with a newline, so a blank line sets it apart
- **The harness's own line (`origin` `mail`, `harness`, or one this build does not know):** one text block, the `<turn-context>` block alone, whose first line is `[harness: TEXT]`, so the model reads it as the harness's, not the human's words; anything ahead of it (a seed, `$$` transcripts) is its own block before it
- **With cache groups (a first message whose instruction pieces carry `cache_point`, mitp 8.47.0):** one `<turn-context>` block per group comes first
  - the seed and the `$$` transcripts come after the group blocks, in the text block (a human's line) or as their own block (the harness's line)
  - then the shape above follows, as before
  - on a new session's first message the first groups carry `cache_control` (see `docs/technical-design.md`, "Cache points")
- **No context:** the plain text, as before, whatever the origin

A seed or catch-up built from the record gives a user entry's context after its text the same way.

Claude's usage limits go to the harness as they come: Claude Code sends a `rate_limit_event` at least once per request, and the core turns each into a `usage-limits` event (fx-microprotocol's `docs/usage-limits.md`): the five-hour and seven-day windows' utilization and resets, the window that limits now, and the overage state. A warning (`allowed_warning`) or a refusal (`rejected`) also shows a notice, as before. The log keeps each one as a `claude-rate-limit` line, at debug.

A turn that fails after a `rejected` event ends with a `limit` on its `turn_end` (fx-microprotocol's `docs/limits.md`), built from that event's fields and never from the result's text:

- `kind` is `window` and `source` is `claude-subscription`
- `window` is the event's `rateLimitType` and `resets_at` its `resetsAt`, each left out when the event has none
- `topup` is true when `overageStatus` is `rejected` too: extra usage is out as well
- `message` is the result's text as given (`You've hit your session limit · resets 6:20pm (Europe/London)`), left out when the result has no text
- a compaction that hits the limit has no `turn_end` of its own, so it is not marked as a limit
- `outcome` stays `failed`, so a harness that doesn't know `limit` treats the turn as before
- a failed turn with no `rejected` event, or after a warning, has no `limit`; the event is forgotten at the start of the next request

The extra-usage spend (what overage costs this month, the cap, a balance when the endpoint gives one) goes to the harness as a `usage-spend` event (fx-microprotocol's `docs/usage-limits.md`, "The extra-usage spend"). Claude Code never reports it, so the core fetches it (`spend.rs`):

- **The call:** `GET https://api.anthropic.com/api/oauth/usage` through `/usr/bin/curl`, made outside the seatbelt, with the token read from Claude Code's login in the keychain (`claudeAiOauth.accessToken`). The URL and both headers go to curl on its stdin as a curl config (`-K -`): never in its arguments, and its environment is cleared. A token with anything but printable ASCII is not used, so it can't add a line to that config. No TLS crate
- **The token** is held in memory for the one call. It is never in the cache, a log line, the event, a notice or a file; a test with a fake curl and a marker token checks every one of those (`spend::tests::token_stays_out`)
- **The cache:** `usage-spend.json` in the user state dir (`usage-spend-NAME.json` for the account NAME, so one account's figures and backoff never disturb another's), shared by every core: the event's fields, `next_after` (epoch seconds, the earliest next fetch), `backoff` (seconds, after a 429) and `refused_login` (the expiry of the login a 401 refused). `usage-spend.lock` (`usage-spend-NAME.lock`) takes one fetch at a time across cores for its account, with a non-blocking lock: a core that finds it held skips. A core with no figures yet leaves `next_after` and `backoff` alone in the file
- **When:** at the core's start and at each `rate_limit_event`, never on idle, and the fetch runs on its own thread, so a turn never waits for it. Every 5 minutes while overage is in use or its status isn't `allowed` (the last `rate_limit_event`), else every 30; a 429 backs off from 5 minutes, doubling to an hour (`Retry-After` wins when longer, up to a day); any other failure waits 5 minutes. After a 401 nothing is fetched until the login's expiry changes. A login within five minutes of expiry is left to the refresh first
- **What is sent:** the cache's figures at the core's start (once figures exist) and whenever `fetched_at` or `failed_at` moves, so every core sends what any core fetched. A failed fetch leaves the earlier figures, marked `failed_at` and `error` (`unauthorised`, `rate-limited`, `network`, `bad-response`); with no earlier figures nothing is sent
- **The log** gets one `claude-usage-spend` line per fetch: the status, curl's exit code, the error word, the milliseconds and the decoded figures, never a header or a body
- **By hand:** `spend::tests::outside_live_usage_spend_fetch` (ignored) makes one real fetch and prints the status, the body's shape (keys and types, no values) and the decoded figures; see [docs/testing.md](docs/testing.md)

The context percentage is of where Claude Code compacts, not of the window handed to it: Claude compacts about 33K tokens below `CLAUDE_CODE_AUTO_COMPACT_WINDOW`, so the percentage reaches 100 just as it does. The core asks Claude for that point (a `get_context_usage` control request, summary detail, which makes no API call; the answer's `autoCompactThreshold`) at the first start and on a respawn from a changed configuration, and keeps it across an account switch and a login refresh; the log says `claude-threshold`. If Claude does not answer, the point is the window less that reserve. The window is clamped to Claude Code's 100K to 1M, so a `compact_at` below 100K behaves as 100K, and the fallback point is then 67K. The percentage, and the status with it, follows each model call within a turn (each `assistant` message's prompt size) as well as the turn's end.

The core reads no config file: none of the four tiers (`~$$/config.toml`, `~$$/config.local.toml`, `$$/config.toml`, `$$/config.local.toml`) is its to read. The harness merges them and hands the core what it needs, on its command line and in `configure`; a test pins that the core opens none of them.

Claude Code's own `# Environment` and `# Environment update` blocks name its
process's directory, this core's private work dir
(`.microspace/claude/work`), not the conversation's. Claude Code 2.1.308 has
no way to hide them short of `--bare`, which never reads the subscription
login, so the core appends a fixed note to the system prompt: ignore those
directories; the conversation's working directory is the `[cwd: …]` line
ending each human message. Claude's built-in tools are off, bar its tool search
(`--tools ToolSearch`), so nothing of Claude's own resolves a path against its
process directory. The tool search stays on because Claude Code defers MCP tools
only when it has it: the toolbox marks the tools it wants up front with
`alwaysLoad`, and the rest sit behind the search instead of loading in full on
every request. Both the search and our server's tools are pre-allowed.

The login: Claude refreshes its login once under five minutes remain, and in
the cage the proxy refuses that (on purpose: a refresh there spends the refresh
token). So the core, outside the cage, reads the login's expiry (only that,
from the keychain) and refreshes it first when under five minutes remain: at
the start of a turn (the turn waits, then goes to the restarted Claude on the
same session), and on an idle check each minute. Never mid-turn, and once per
login (a failed refresh shows one notice). A turn that starts with five to ten
minutes left can still cross the window mid-turn: the after-failure path (the
login expired, refresh, send the turn again) stays as the fallback.

The core's design is in [docs/functional-design.md](docs/functional-design.md) (what it does) and [docs/technical-design.md](docs/technical-design.md) (how); the harness's side and the spike findings are in fx-microharness's [docs/core-design.md](../fx-microharness/docs/core-design.md); the wire specs are in fx-microprotocol: the core protocol in [docs/core-protocol.md](../fx-microprotocol/docs/core-protocol.md), the conversation record in [docs/segment-format.md](../fx-microprotocol/docs/segment-format.md).

## Layout

The shared crates (`microprotocol`, `microprotocol-util` and `microprotocol-log`) live in fx-microprotocol and are git
dependencies pinned to one tag (`v8.25.0`) of the checkout at `../fx-microprotocol/`,
so this repo must sit in this layout:

```
fx-agents/
  fx-microprotocol/   the shared crates (microprotocol, microprotocol-testkit)
  fx-microharness/    the harness
  fx-microloop/       the micro core
  fx-microclaude/     this repo
  fx-nanomcp/         the MCP relay
```

The wire protocol is fx-microprotocol's: a change to it starts there.

The workspace builds into `tmp/target/` (set in `.cargo/config.toml`), so
building and checking work inside this microspace's sandbox. fx-microharness finds
its cores (and fx-nanomcp) as siblings of its own executable, so a fresh
build in `tmp/target/` cannot run end to end: install the development build
(the shared `install-binaries`, into `~/.cargo/bin/` beside `fx-microharness`; fx-nanomcp
installs the relay), then run the installed `fx-microharness --core claude`.

A release is test, commit, tag, push, publish, install (the `ship` skill). The test step is the shared global `release-gate` unsafe script, configured for this repo by `.microspace/release-gate.toml`: `mode` `quick` (the default) runs only the tests of the crates changed since the last `v*` tag, and `mode` `full` runs the whole suite under instrumentation with the line-coverage floor. Publishing puts the built binary on the tag's GitHub release, for `fx-agents-install` on a laptop without the source: `cargo build --release -p microclaude`, tar `fx-microclaude` from `tmp/target/release/` into `tmp/release/<version>/fx-microclaude-<version>-aarch64-apple-darwin.tar.gz` (with `COPYFILE_DISABLE=1`, so no `._*` files), and run the `publish-release` safe script on that directory (it writes `SHA256SUMS` and creates or updates the release). Installing a release means installing what was published: the `install-release` safe script, with the version just published, waits for it to be the latest release and installs it with `fx-agents-install`. `install-binaries` (the shared global reported script, configured by `.microspace/install-binaries.toml`) is for development builds only, never for a release.

## Build and test

```bash
cargo build --offline
cargo nextest run --profile inside   # all but the tests that run outside the sandbox
```

Two nextest profiles partition the tests: `inside` (runs inside the sandbox) and `outside` (the tests that nest `sandbox-exec`, so run outside the sandbox, behind the human's approval); the outside tests and why are in [docs/testing.md](docs/testing.md).

On GitHub, `.github/workflows/ci.yml` runs both profiles on a macOS runner; start it by hand from the Actions tab. The code is under the [MIT licence](LICENSE).

The build goes to `tmp/target/` (`target-dir` in `.cargo/config.toml`), and `xcrun`'s lookup cache to `tmp/xcrun_db` (`[env] xcrun_db`): rustc and the `/usr/bin/cc` shim look their tools up through `xcrun`, whose default cache in `/var/folders/` the sandbox denies.

`fx-microclaude --profile ARGS...` prints the seatbelt profile those
arguments compile to.

## Claude accounts

An account is a Claude Code config directory: `default` is `~/.claude` (the core leaves `CLAUDE_CONFIG_DIR` unset), another is `~/.claude-NAME/`, whose `projects` is a symlink to `~/.claude/projects`, so every account shares the conversations' sessions. The record is `$(user-state)/claude-accounts.json` (`{active, accounts: {name: {dir, email}}}`; no token), written only by the harness's account commands; the core only reads it, and a missing or damaged file, or an unknown active name, reads as `default`.

- **Spawn:** `claude` (and the login refresh) runs with `CLAUDE_CONFIG_DIR` set to the active account's directory, unless it is the default
- **Switch:** before each turn (and each `/compact`) the core reads `active`; when it differs from the account its `claude` runs under, it stops `claude` and starts it again on the same session under the new account (a notice and a `claude-account-switch` log entry say so). A turn in flight finishes under the old account; a switch never happens while a request runs
- **A compact that names its account** (`compact.account`, mitp 8.35.0; the core claims `compact-account` in `ready`): the core skips the read of `active`. Its `claude` runs under that account: it compacts as above, warm. It runs under another: the compaction fails (an error notice, a `compact-account-refused` log entry, no `compacted`, no restart), and the next turn reads `active` as usual
- **Figures:** the usage-limits and usage-spend events carry an `account` (the name; `default` for the default). Each account has its own usage-spend cache and lock (`usage-spend-NAME.json`, `.lock`; `default` keeps `usage-spend.json`), and a cache file records its account: one for another account is ignored. After a switch the new account's cache says when its fetch is due
- **A damaged record:** an unreadable or unparsable record, or an active name it does not record, runs the default account, with one warning notice and one `claude-accounts-damaged` error line in the log; a missing record is just the default account, silently
- **Login:** the usage-spend fetch reads the account's own login: the keychain item `Claude Code-credentials` for `~/.claude`, else `Claude Code-credentials-<first 8 hex of the SHA-256 of the directory path>`, else `<dir>/.credentials.json`. When a non-default account's login has expired, the notice names `fx-microharness --add-claude-account NAME`
- **Sandbox:** the seatbelt already allows `~/.claude*` and the keychain, so an account directory needs no rule

The symlink assumption (Claude Code follows `projects` and resumes a session first written under another directory) has a one-off check, an ignored outside test (docs/testing.md).

## Data and `--check-data`

The core keeps one file of its own: `claude-session` in each agent's directory (`.microspace/agents/<id>/`, or `.microspace/convos/<id>/` where `agents/` does not exist), naming the Claude Code session for that conversation. It reads only the current format (`mica-claude-session`, version 1) and never migrates, converts or replaces another: a file in any other format is old data.

A second file, `claude-start-cache`, is only a diagnostic: the last Claude start's prompt and tool hashes, account and model, which the `start-cache` log line compares against. It has no format marker and is disposable: an unreadable or missing one makes the next start log `first`, and `--check-data` does not list it.

- `fx-microclaude --check-data [PATH...]` lists each `claude-session` it cannot read, one JSON line `{"path","reason"}` each (mitp's `datacheck` prints them and picks the exit code), and changes nothing. A PATH is a microspace, its `.microspace/`, its agent store (`agents/`, else `convos/`) or one agent's directory; with none, the current microspace. Exit 0: all current (nothing printed); 1: it listed something; 2: the check itself failed
- At startup the core runs the same check on its own conversation's directory. (`--session-log` is accepted and ignored: the events are lines of the plain log.) Given old data it sends a `fatal` naming the file and why, and points at `fx-agents-install` (which archives such data) and fx-microscope's safe mode; it leaves the file as it was
- A conversation with no `claude-session` is a new one: the core creates the file, in the agent's directory, which the harness has already made. A directory that is gone (the agent was renamed or deleted while this core ran) is never made again, since that would leave a ghost agent in the listing: the core runs on with an unsaved session id
- Claude Code's own session store and login file are Claude's data, not read here for their format

`tmp/spike/` (not tracked) holds the spike and end-to-end scripts.
