# fx-microclaude technical design

How the claude core works. What it does is in [functional-design.md](functional-design.md). The wire is fx-microprotocol's: the core protocol in [core-protocol.md](../../fx-microprotocol/docs/core-protocol.md), the conversation record in [segment-format.md](../../fx-microprotocol/docs/segment-format.md), the accounts in [claude-accounts.md](../../fx-microprotocol/docs/claude-accounts.md). The harness's side is in fx-microharness's [core-design.md](../../fx-microharness/docs/core-design.md); the relay is fx-nanomcp's, in its `docs/technical-design.md`.


## Layout

- **One crate,** `microclaude` (bin `fx-microclaude`), in `crates/microclaude/`
- **The shared crates** `microprotocol` and `microprotocol-util` are git dependencies pinned to one tag of fx-microprotocol (the tag is in `Cargo.toml` and the README)

| Module       | What it holds                                                                              |
| ------------ | ------------------------------------------------------------------------------------------ |
| `main.rs`    | the arguments, the serve loop, Claude's argv and environment, the event translation, login |
| `account.rs` | the active Claude account and how `claude` runs under it                                   |
| `sandbox.rs` | Claude's seatbelt profile, on the shared core cage                                         |
| `spend.rs`   | the extra-usage spend fetch, its cache and its schedule                                    |

- **Events** are lines of the plain log below, through mitp's `sessionlog` (`event: <kind> {fields}`), each at its level: the core logs its own there (`claude-account-switch`, `claude-login-refreshed`, `claude-usage-spend` and the like)
  - info: `claude-result` (usage, duration, turns, never the reply), `claude-call`, `claude-compacted`, `claude-account-switch`, `start-cache`, `claude-reply-split` (a reply cut early by another event while its call is open: the call's id and the breaking event's type, numbers and names only)
  - `claude-result` names the turn's `model`, and carries `model_usage_total` (Claude's `modelUsage`)
    - `model` is the last `assistant` event's model (a subagent's events, with a `parent_tool_use_id`, don't count); failing that, the one model in `modelUsage`; null when none is known, never missing
    - `model_usage_total` is the process's running total, not the turn's: per-turn figures are the `claude-call` lines
  - `claude-call` is one line per model call, written at its `message_stop` (item 020129; `cache-report`, item 002522, reads it)
    - fields: `id`, `model`, `input_tokens`, `output_tokens` (final, from `message_delta`), `cache_read_input_tokens`, `cache_creation_input_tokens`, `request` (`turn` or `compact`)
    - never any content, and under 300 bytes
  - `start-cache` is one line per Claude process, at its first model call's usage (item 151127)
    - fields: `cache_read`, `cache_created`, its `cache_5m` and `cache_1h` split, `input`, `account`, `model`, the hashes `system_prompt` and `tools`
    - against the last start (the state file `claude-start-cache` in the conversation dir): `first`, `same_prompt`, `same_tools`, `same_account`, `same_model`
    - hashes only, never prompt text; `grep start-cache current.log`: all `same_*` true with a low `cache_read` is a miss with no change
    - `points_marked` and `point_chars`: the cache points this core put on the session's first message, and the characters before each (0 and empty when the core began on a resume)
    - a respawn of the same session (account switch, login refresh) logs them again, as the points stay in Claude Code's history
  - warning: `claude-login-expired`, `claude-login-refresh-failed`, `claude-tools-missing`, `claude-session-lost`, `claude-empty-turn`, `instructions-diff-unapplied` (a diff block the seed could not apply: level, path and the two hashes), `submit-field-unreadable` (a `submit`'s `direct_output`, `mail` or `instructions` that cannot be read: the field's name, the error's kind, line and column, never its content; the turn goes without it)
  - error: `api-error`, `claude-accounts-damaged`, `load-unreadable`, `cache-points-refused` (a failed request whose error names `cache_control`: `points_marked` and the error text, beside `api-error`)
  - debug: the rest, `claude-stderr` (cut to 2 KiB) and `claude-message` (role and the content's size in JSON bytes) among them
  - no event carries a message's contents or a turn context
- **The plain log** is mitp's `microprotocol-log` (its `docs/logging.md`): `$(user-state)/logs/fx-microclaude/`, and each line also to stderr
  - at info: the start and stop with the version, Claude started (pid, account, resumed, sandboxed) and ended with its exit status
  - a bad exit status at a planned stop is a `warning`, with Claude's last stderr lines
  - a Claude that exits mid-conversation is `error`; a fatal error in `main` is `critical`, just before the exit
  - contents (messages, prompts, replies) are never logged at info


## Cache points

- **Why:** a new agent should read the shared start of its instructions from cache (items 112645, 002658)
- **Layout:** mitp's `user_content_full` puts one `<turn-context>` block per cache group first when a piece carries `cache_point`
  - `turn_content` keeps them first
  - the seed and the `$$` transcripts come after them
- **Marking:** `Session::mark_points` puts `cache_control` `{"type": "ephemeral", "ttl": "1h"}` on the first group blocks of a new Claude session's first message, through mitp's `mark_cache_points`
    - Claude's own points are 1 hour too: see `ENABLE_PROMPT_CACHING_1H` below
  - never on a resume (Claude Code holds that history), and never on a later message with pieces
  - how many: `CoreConfig.cache_points` (the `prompt-cache-points` setting, 0 to 2), else `DEFAULT_CACHE_POINTS`, 1
- **Why 1:** the test in `scripts/cache-points-test.py` (reports in `docs/cache-points-test/`, Claude Code 2.1.332) found 2 points refused (`Found 5` of the 4 allowed: Claude Code puts 3 of its own) and 1 kept, with 20k tokens read by a later session of any role
  - run it again after a Claude Code update (it makes about 25 real calls)
- **Seeding:** `split_instruction_blocks` reads the leading run of blocks of every `<turn-context>` in a message, so the groups of a first message come back whole in a seed and a catch-up
- **A refusal** logs `cache-points-refused` (`points_refused`)
  - the way back is `prompt-cache-points = 0`
  - then a fresh session: `context-clear`, or a restart without resume


## The command line

- **Required:** `--conversation DIR` (the agent's directory), `--socket PATH` (the toolbox socket), `--relay PATH` (fx-nanomcp), `--cwd DIR` (the core's private work directory, `.microspace/claude/work`, where Claude runs), `--effort` (`low`, `medium`, `high`, `xhigh`, `max`; no default: the harness passes the model's effort)
- **Optional:** `--session-log PATH` (accepted and ignored: an older harness still passes it), `--proxy-port PORT`, `--model`, `--max-output-tokens` (default 32000), `--no-sandbox`, `--version`
- **The environment:** the harness sets `FX_LOG_LEVEL` (`trace` to `critical`; default `info`; an unknown one refuses the start) and `FX_LOG_AGENT` (the agent's address, or its name, on each log line)
- **For tests, trusted like the harness:** `--claude PATH` (else the first `claude` on `PATH`, links followed), `--login-file PATH` (the login's expiry, instead of the keychain), `--curl PATH`
- **Diagnostics:** `--profile ARGS...` prints the seatbelt profile those arguments compile to; `--check-data [PATH...]` runs mitp's `datacheck` over the conversations' session files
- **At startup,** the conversation's session file is checked (`session_findings`); any finding sends `fatal` and exits 1, changing nothing


## Claude's argv

```text
claude -p --input-format stream-json --output-format stream-json --verbose --include-partial-messages
  --tools ToolSearch --setting-sources "" --strict-mcp-config --mcp-config <run dir>/claude-mcp.json
  --allowedTools mcp__mica,ToolSearch --system-prompt <prompt + CWD_NOTE> --system-prompt-snapshot off
  [--model M] --effort E (--resume ID | --session-id ID)
```

- **No built-in tools but `ToolSearch`,** no settings files, and only the MCP config the core writes
- **The MCP config** (`claude-mcp.json`, beside the socket in the harness's run directory) names one stdio server, `mica`: the relay's canonical path, with `--socket PATH` and the toolbox token in `MICA_TOOLBOX_TOKEN`; the toolbox marks the tools to load up front with `_meta["anthropic/alwaysLoad"]`, and Claude Code defers the rest behind `ToolSearch`
- **The system prompt** is `configure`'s, with `CWD_NOTE` after it: Claude's own environment block names the core's work directory, never the conversation's, so the note points it at the `[cwd: ...]` line instead
- **`--resume`** when the session has started or is already in Claude's store, else `--session-id`


## Claude's environment

- **Scrubbed** (`scrub_env`): every `CLAUDE*` and `ANTHROPIC_*` variable, `MAX_THINKING_TOKENS`, the proxy variables and the toolbox token, so nothing from the shell steers Claude's auth, endpoint or thinking
- **Then set:**

| Variable                                   | Value                                                                                                                                                                  |
| ------------------------------------------ | ---------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `DISABLE_AUTOUPDATER`                      | `1`                                                                                                                                                                    |
| `CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC` | `1`                                                                                                                                                                    |
| `CLAUDE_CONFIG_DIR`                        | the account's directory, for any account but `default` (`Acct::apply`)                                                                                                 |
| `CLAUDE_CODE_MAX_OUTPUT_TOKENS`            | `--max-output-tokens`                                                                                                                                                  |
| `MCP_CONNECTION_NONBLOCKING`               | `0`: Claude waits for the toolbox before its first turn                                                                                                                |
| `MCP_CONNECT_TIMEOUT_MS`                   | `30000`                                                                                                                                                                |
| `CLAUDE_CODE_MCP_AUTO_BACKGROUND_MS`       | `0`: a long tool result always comes back inline                                                                                                                       |
| `CLAUDE_CODE_TMPDIR`                       | the temp directory                                                                                                                                                     |
| `CLAUDE_CODE_AUTO_COMPACT_WINDOW`          | `compact_at`, clamped to 100K..1M                                                                                                                                      |
| `ENABLE_PROMPT_CACHING_1H`                 | `1`: Claude's own cache points, compaction's included, are 1 hour (the API refuses a 1-hour point after a 5-minute one, 124204); `FORCE_PROMPT_CACHING_5M` is scrubbed |
| `HTTPS_PROXY`, `HTTP_PROXY`                | `http://127.0.0.1:PORT`, with `--proxy-port`                                                                                                                           |


## The seatbelt

- **The shared core cage** (`microprotocol_util::cage::Cage`), which cages fx-microloop too, with Claude's own allowances added in `sandbox.rs`; `--no-sandbox` runs Claude without it
- **Reads:** Claude's install directory, the relay, `~/Library/Keychains` (the login), and everything it may write
- **Writes:** the work directory, the temp directory, Claude's config (`^HOME/\.claude`, which covers every account's `~/.claude-<name>/`), and the relay's log folder, `$(user-state)/logs/fx-nanomcp/` (that folder alone)
  - the cage can't create `logs/` above it, so the core makes the folder (0700) before it starts Claude
  - the relay's MCP config sets `FX_LOG_LEVEL` and `FX_LOG_AGENT` in its environment, the core's own
- **Network:** the session proxy's port and the toolbox socket only; the global config's `[toolbox]` rules must allow `api.anthropic.com`
- **Processes:** Claude may run others (the relay among them)


## The session file

- **`claude-session`** in the conversation's directory: `{"format":"mica-claude-session","version":1,"id":...,"started":...}`
- **`started`** is set (`mark_started`) by the first result that did not fail, so a session Claude never answered is started afresh with `--session-id`
- **Claude's store** is `<account dir>/projects/<cwd, each non-alphanumeric as '->/<id>.jsonl` (`in_claude_store`), the active account's own folder; there is no fallback to `~/.claude`
- **A lost session** (started, but gone from the store) gets a fresh id at the first `configure` (`replace_lost_session`), a warning, and a seed from the record
- **A directory that has gone** is never made again: a renamed or deleted agent leaves no ghost


## The serve loop

- **Inputs** come on one channel: the harness's commands on stdin, Claude's stdout lines and its exit (each tagged with the generation of the Claude that wrote it, so a stopped Claude's late lines are dropped), and the spend fetch's results
- **The idle check:** after 60 seconds with no input, `refresh_ahead`
- **The record check:** every 10 seconds, on a pass of the loop (it waits that long for input, so it runs when nothing arrives), `follow_record` reads the account record; on a change of `active` the spend watch moves to the new account and forces one fetch for it, in a turn or not (`FX_MICROCLAUDE_RECORD_CHECK_MS` sets the milliseconds: a hook for the tests). Claude itself still moves only at the next turn
- **Claude exiting** on its own fails a running turn ("claude exited mid-turn") and ends the core with `fatal`
- **`load`:** the entries are kept for the seed and the catch-up
- **The first `configure`:** spawns Claude under the active account, asks for its compaction threshold (a `get_context_usage` control request, id `mica-ctx-N`), sends `ready`, and starts the spend watch
- **A later `configure`:** answered with `status`; a change of system prompt or window restarts Claude on the same session, but only when idle (else it is logged and ignored)
- **`submit`:** `switch_if_needed` (the account), `refresh_ahead` (the login), then the seed or catch-up and the turn's content (`context::user_content_full`, so a `mail` or `harness` origin is the harness's block, and the submit's `direct_output` copies, `mail` and `instructions` ride inside the `<turn-context>` block; the submit's every field reaches the model, which is why the `ready` claims `features: ["instructions"]` (mitp 8.23.0); `Submit::content` can't be called here, since `before` (the seed) rides in the same text) as one stream-json user message
- **`resend`:** the last turn again; with nothing to resend, a warning and a `failed` `turn_end`
- **`append`:** a `$$` transcript, written as a user message with no turn
- **`compact`:** `switch_if_needed` and `refresh_ahead`, then a `/compact` user message
- **`interrupt`:** a `control_request` of subtype `interrupt`
- **`yield`:** the running turn ends once its tool results are in
- **The spend** is polled at the first spawn, on an account switch and on every `rate_limit_event`; the fetch runs off the loop and reports back as an input


## Claude's events

`Session::on_claude` translates each stream-json line:

| Claude's line                                                              | What the core sends                                                                                                                                                                                                                 |
| -------------------------------------------------------------------------- | ----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `stream_event` text delta                                                  | `answer-delta`, held back until the block is more than whitespace                                                                                                                                                                   |
| `assistant`                                                                | `answer`, `thinking-delta` with each thinking block's text (live only, never recorded) then a thinking dot, `tool_use`; a `status` after each model call                                                                            |
| `stream_event` `message_stop`                                              | the reply's `assistant` entry and its `tool_call` entries, together                                                                                                                                                                 |
| `user` (tool results)                                                      | a `tool_result` entry each, never with a `show` or a `direct` (miha adds both): Claude Code passes no `_meta["mica/show"]` through                                                                                                  |
| `system` `init`                                                            | a log line; a warning when the toolbox's tools are missing                                                                                                                                                                          |
| `system` `status` compacting                                               | "Compacting..." once                                                                                                                                                                                                                |
| `system` `compact_boundary`                                                | a notice; the next synthetic user message is the summary, framing stripped (`summary_of`), sent as `compacted`, `kept` 0                                                                                                            |
| `system` compaction failed                                                 | an error notice, and no `compacted`                                                                                                                                                                                                 |
| `system` `thinking_tokens`                                                 | a thinking dot                                                                                                                                                                                                                      |
| `control_response`                                                         | the compaction threshold (`autoCompactThreshold`)                                                                                                                                                                                   |
| `rate_limit_event`                                                         | a `usage-limits` event with the account; a notice when not allowed; a spend poll                                                                                                                                                    |
| `result`                                                                   | `turn_end` (`answered`, `interrupted` or `failed`, with `limit` from `limit_of`), and a usage event only if no call sent one; `compact` ends in a `status`                                                                          |
| a model call's end (`message_stop`, or the result when the stream was cut) | one usage event per message id, each figure from `message_delta` when it has it, before the entries filed at that end: prompt size, cache reads and writes, final output (`call_usage`), numbers only; a reply cut early sends none |

- **Synthetic-model messages** (Claude Code's own) are shown, never recorded
- **An empty turn** sends a warning
- **The context percent** is the prompt's tokens × 100 / the threshold (`compacts_at`); until Claude answers the control request, the threshold is the window less `COMPACT_RESERVE`
- **Every status** also carries `compacts_at` (that threshold, the denominator of the percent; absent with no threshold) and `overhead_tokens` (`CLAUDE_OVERHEAD_TOKENS`: what Claude Code adds to each request), for the harness's estimate of the context before the first call (175629)


## Seed and catch-up

- **The seed** (`history_seed`), for a session Claude has not seen: the context built from `load`, as framed text, newest messages kept within `compact_at` × 2 characters (about half the threshold; at least 2000), a tool call's arguments or result clipped to 500; none when nothing was ever answered
  - **instruction blocks** (item 150310, `<instructions id=".." level=".." path="..">` ... `</instructions id="..">` in a user entry's context) are taken out of the history: the newest copy of each file (by level and path) goes first, outside the budget, and the older copies drop
  - only the run of blocks that opens each `<turn-context>` of a user entry counts (after a harness-started turn's `[harness: ...]` line, which stays), so the groups of a first message with cache points come back whole
  - a block in the human's text, or later in a context, stays plain text
  - a `<turn-context>` left empty once its blocks are lifted is dropped (`strip_empty_contexts`), old-layout messages included
  - a block ends only at the close tag with its own id, so a file's own `</instructions>` text can't end it
  - the key is (level, name): a file's `path`, or the fixed `name` of a piece with no file (`skills`, `rules-on-demand`)
  - a removal block (`removed="true"`, no text) is the newest of its key and drops that key from the seed
  - mitp's form (v8.22.0) puts a bracketed `[instructions ID: ...]` note line before each block: it is lifted with its block and kept with it in the seed, so the text stays framed as file data, never the harness's voice; the seed's header says "as sent", not "the harness gave"
  - mitp escapes `<` of any `instructions` tag in a file as `&lt;`; the id-matched close needs no more
  - `name` and `removed` are micl's superset of mitp's form (mitp sends `path` only, so far)
  - **diff blocks** (item 081939, mitp's `diff="true" from=".." to=".."`, from the release after v8.26.0): the seed builds each file's newest text from the chain
    - a whole block starts the key's text, and each later diff block is applied to it with `microprotocol::instructions_diff::apply_diff` (on the unescaped text)
    - the seed then holds one whole block of the newest text, written again by `context::instructions_blocks`, so it is escaped as mitp escapes it
    - a removal drops the key, and a whole block after it starts the key again
    - a diff that does not apply (the hash of its `from` is not the text's, or the key has no whole block) is kept as sent, in order, after the key's last whole block; the later diffs of that key follow it; a `instructions-diff-unapplied` warning names the level and path, never the text
  - the catch-up lifts the blocks the same way (`split_instruction_blocks` with the gap's start index)
- **The catch-up** (`catch_up`, `unseen`), on a resume: the entries after the last one the claude core wrote (`session` and `compaction` entries name their core), labelled with the providers that wrote them
  - **instruction blocks:** the blocks in the gap's messages are taken out and come first, outside the budget, as the newest text of each file the gap touched
  - the chain is read over the whole view, so a diff in the gap has its base from before the gap
  - a file the gap did not touch is not repeated: Claude's own session has its copy
- **Both apply `context::normal_view`:** Claude is never the emergency provider
  - miha already sends the applied view, so this guards a raw record
  - the catch-up keeps the view's entries from the gap's first `seq` on
- **Both go ahead of the next submit,** once


## The login

- **The expiry** is read outside the cage, and only the expiry: from the account's keychain service (`spend::read_login`), else its `.credentials.json`, or `--login-file` in tests
- **Refresh ahead** (`refresh_due`): when under five minutes remain, Claude is not busy, and this expiry has not been tried
- **Refresh after failure:** a result that says the login expired refreshes, restarts Claude, and sends the turn (`session.sent`) again, once; a failed refresh ends the turn `failed`
- **The refresh** (`refresh_login`) runs outside the cage, under the account, with a 120-second timeout:

  ```text
  claude -p "Reply with the word OK." --output-format json --tools "" --setting-sources "" --strict-mcp-config --no-session-persistence --model haiku
  ```

- **A failed refresh** sends one notice per login, with the account's `login_hint`


## Accounts

- **`Acct`** is a name and a config directory; `default` is `~/.claude`, with `CLAUDE_CONFIG_DIR` left unset (`is_default` compares canonical paths)
- **The record** is `$(user-state)/claude-accounts.json`, written only by the harness's account commands and read leniently here: missing is `default`; damaged, or naming no recorded account, is `default` with one notice (`report_damage`)
- **Read before each turn and `/compact`** (`switch_if_needed`): a different account stops Claude and starts it again on the same session under the new one, with a notice, and moves the spend watch to it; a turn in flight finishes under its own account
- **A `compact` with `account`** (mitp 8.35.0, `FEATURE_COMPACT_ACCOUNT` in `ready`) skips `switch_if_needed`: the named account is `claude.account.name`, or the compaction is refused with a notice and a status line, and no respawn


## The spend

- **The fetch:** `GET https://api.anthropic.com/api/oauth/usage` with the account's login, beta `oauth-2025-04-20`, through `/usr/bin/curl -K -` (the config, token included, on stdin, never in argv)
- **The cache:** `usage-spend.json` in the state directory (`usage-spend-NAME.json` for an account other than `default`), shared by every claude core of that account, with a lock file of the same stem; it records its account, and one for another account is ignored
- **The windows:** the same body gives `UsageLimits::from_oauth_usage` (`five_hour`, `seven_day`); they are kept in the cache's `limits` key, tagged with the account, and sent as a `usage-limits` event with the spend (at the first spawn, at a switch, whenever a fetch changes them); a switch of the record forces one fetch for the new account (`Watch::follow`, `refresh_with` with `force`: still one at a time under the lock), so its figures are fresh within seconds, not at the next turn or when its cache falls due
- **The schedule** (the cache's `next_after`, the earliest next fetch, checked at each poll): every 5 minutes while overage is in use or its status is not `allowed`, else every 30; a 429 backs off from 5 minutes, doubling to an hour (a longer `Retry-After` wins, believed up to a day); any other failure waits 5 minutes; a login near expiry is left to the refresh first
- **A 401** records the refused login's expiry (`refused_login`): no fetch until the login changes
- **One fetch at a time** across the account's cores, under a non-blocking lock; a core that finds it held skips
- **The token** lives in memory for the one call: no file, log line, event or cache holds it, and curl's environment is cleared
- **`Watch`** sends the cache's figures at the start and whenever `fetched_at` or `failed_at` moves; a failed fetch keeps the earlier figures, marked with the error


## Testing

- **Unit tests** in each module, and the integration tests in `tests/serve.rs` (a fake `claude` shell script) and `tests/login.rs`
- **The `inside` and `outside` profiles** partition the suite; the `outside_` tests nest `sandbox-exec`: see [testing.md](testing.md)
