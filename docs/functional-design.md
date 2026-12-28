# fx-microclaude functional design

What the claude core does, for the human at the prompt and for the harness that spawns it. How it does it is in [technical-design.md](technical-design.md). The wire is fx-microprotocol's: the core protocol in [core-protocol.md](../../fx-microprotocol/docs/core-protocol.md), the conversation record in [segment-format.md](../../fx-microprotocol/docs/segment-format.md). The harness's side (spawning, gates, the cores) is in fx-microharness's [core-design.md](../../fx-microharness/docs/core-design.md).


## What it is

- **The claude core of MICA:** fx-microharness spawns one core per conversation; `fx-microharness --core claude` (or `/provider claude-code`) picks this one, which runs the turns through the Claude Code CLI on the user's Claude subscription, for personal use
- **The other core** is fx-microloop, which calls an LLM API provider directly; a conversation can move between the two, and each catches up on the other's turns
- **One long-lived Claude Code per conversation:** a `claude -p` speaking stream-json both ways, inside a seatbelt, for as long as the conversation is open
- **The harness owns the human side:** the REPL and front ends, the gates, the conversation record and the config; the core reports what the model did and reads and writes no conversation file
- **No config of its own:** everything arrives in `configure` (the system prompt, the compaction budget) and on the command line; Claude Code itself reads no settings files


## Tools

- **Every tool comes from MICA's toolbox,** through the fx-nanomcp relay, as Claude's one MCP server, `mica`; Claude's built-in tools are off, except `ToolSearch`, which loads the toolbox's deferred tools on demand
- **The gates are the harness's:** every tool call goes through the toolbox and its approvals; Claude Code's own permission prompts never appear
- **Claude waits for the tools** before its first turn, and the core warns when the toolbox's tools are missing
- **A long tool call's result comes back inline,** never as a background task


## Turns

- **Streaming:** while Claude writes a text block, its pieces reach the front ends as they come; a block of only whitespace shows nothing
- **Thinking** shows as dots, and its text goes live to front ends as `thinking-delta` (never recorded)
- **The record:** each reply goes to the harness as an `assistant` entry with its `tool_call` entries, then each `tool_result` once it is final
- **Interrupt:** Ctrl-C while waiting for the model stops the turn, which ends `interrupted`
- **Yield:** a slash command that switches conversations asks the running turn to end once its tool results are in
- **Resend:** a bare Enter resends only when there is something to resend; otherwise the core warns and the turn fails
- **Shell runs:** a `$$` run's transcript is appended to Claude's context without a turn
- **An empty reply** shows a warning
- **The turn context:** the harness's environment lines and a mail or harness nudge reach Claude as the harness's own block, never as the human's words


## Context and compaction

- **The context percent** at the prompt is the share used of the window before Claude Code compacts, updated after every model call
- **Claude Code compacts on its own** near the window MICA configured (`compact_at`), and on `/compact`; the core reports the summary to the harness, which opens a new segment with it
- **Compaction instructions:** when `configure` carries `compact_instructions`, the core passes Claude Code a `PreCompact` hook (`--settings`, inline JSON, exec form of `/usr/bin/printf`) that prints the text
  - Claude Code adds the hook's output to its own summary prompt, for manual and automatic compactions; it never replaces that prompt
  - no text means no `--settings`, as before
  - a changed text in a later `configure` restarts Claude on the same session, like a changed system prompt
  - the hook's echo (a replayed `<local-command-stdout>` message) is never taken as the summary
  - checked live on Claude Code 2.1.332, the earliest version tried
- **Compaction shows** as a notice and "Compacting..." while it runs; a failed one shows an error, and the conversation goes on as it was
- **A change of system prompt or window** restarts Claude on the same session, between turns, never mid-turn


## Sessions, seeding and catch-up

- **Resume:** the core keeps Claude Code's session id in the conversation's directory, and resumes that session when the conversation reopens
- **Seed:** a conversation Claude has never seen (begun on the other core, or with its session lost) starts a fresh session, seeded with the record's recent history, within a budget
- **Catch-up:** on a resume, the turns another core took since the claude core last ran go ahead of the next message, so Claude knows what happened
- **A lost session** (no longer in Claude Code's store) is replaced with a fresh one, seeded from the record, with a warning
- **A deleted conversation** is never brought back: the core never recreates a directory that has gone


## Usage limits and spend

- **The usage limits:** Claude's rate-limit reports go to the front ends as they arrive (five-hour and weekly windows), with a notice when a limit stops a request
- **A turn a limit stopped** ends `failed` with a `limit` saying which limit and when it resets, so the harness can say so and wait
- **Extra usage:** the core fetches the account's extra-usage spend from Anthropic's usage endpoint now and then, and sends the figures as they change; all claude cores of an account share one cache


## Login

- **Refresh ahead:** a Claude Code login lasts a few hours, and a `claude -p` that is already running cannot renew it; the core refreshes it when under five minutes remain, at the start of a turn (the turn waits) and on an idle check each minute, never mid-turn
- **Refresh after failure:** a turn that fails on an expired login refreshes it, restarts Claude on the same session and sends the turn again, once
- **A failed refresh** shows one notice per login, with how to sign in again


## Claude accounts

- **More than one subscription:** the human can keep several Claude accounts (each its own Claude Code config dir and login), added with `fx-microharness --add-claude-account NAME`
- **The active account** is in `$(user-state)/claude-accounts.json`; the default account is Claude Code's own `~/.claude`
- **Every conversation is found under every account:** each account's `projects` is linked to `~/.claude/projects`
- **A switch takes effect at the next turn or `/compact`:** Claude restarts under the new account on the same session, with a notice; a turn in flight finishes under the account it began with
- **A `/compact` that names an account** runs only under that account: warm when the core already runs under it, refused when it runs under another
- **Each account has its own** usage limits and extra-usage spend, reported with the account's name
- **A damaged accounts record** (or an active name it does not record) is reported once, and the core runs the default account meanwhile


## Data

- **`--check-data [PATH...]`** lists the conversations' session files this core cannot read (a PATH is a microspace, its dotdir, its agent store or one agent's directory; none means the current microspace): exit 0 for none, 1 for any, 2 when the check itself failed; it reads only
- **At startup,** a session file in a format this version does not read stops the core with a `fatal`, and is never changed: fx-agents-install archives such data
