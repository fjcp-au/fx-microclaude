# Microspace-level instructions for AI agents

This microspace develops `fx-microclaude`: the claude core of the 'fx-microharness' harness (MICA). It drives the Claude Code CLI (`claude -p`) and is spawned by fx-microharness once per conversation. `fx-nanomcp`, the MCP relay Claude spawns inside its seatbelt, is fx-nanomcp's, in its own repo (agent `nmcp`); this repo's side is only spawning Claude Code with the relay (its path from `--relay`) as its MCP server, and the seatbelt's allow for it.

fx-microharness is ALSO the agent harness used to do work in this microspace.

Keep the two uses clear: this repo builds one *part* of the harness (the claude core binary), and the work here is *done with* the harness (the installed `fx-microharness` from its last release, which spawns the installed `fx-microclaude`).

- The shared crates (`microprotocol`, `microprotocol-util`, `microprotocol-log`) are git dependencies pinned to one tag (see `Cargo.toml`) of the fx-microprotocol repo (`../fx-microprotocol/`, beside this repo in `fx-agents/`); this repo cannot build without that checkout there
- The wire protocol belongs to fx-microprotocol: a change to it starts with its agent, `mitp`, by macromail
- The workspace builds into `$/tmp/target/` (set in `.cargo/config.toml`): `cargo check`, `clippy` and `build` work in the sandbox; the tests run inside the sandbox too, except the outside ones (names start with `outside_`: they nest `sandbox-exec`), which are the nextest profile `outside`; the two profiles, `inside` and `outside`, partition the suite (`docs/testing.md`)
- End-to-end testing goes through the install: the shared global `install-binaries` (configured by `.microspace/install-binaries.toml`) puts a development build of `fx-microclaude` into `~/.cargo/bin/` beside `fx-microharness` (fx-nanomcp installs the relay), which finds its cores as sibling binaries; then run the installed `fx-microharness --core claude`
- Run `release-gate` (sandboxed, no prompt) before a release, and `release-gate` with `unsandboxed: true` (the human's y/N) only for the outside profile, and for the end-of-day full run. Daytime releases gate with the shared global `release-gate` script (configured by `.microspace/release-gate.toml`), `mode` `quick` (the default: only the changed crates' tests, no coverage); `mode` `full` (the whole suite under instrumentation, with the coverage floor) runs only on arch's scheduled regression run
- A release installs what it published, with the `install-release` safe script (the `ship` skill), never `install-binaries`
- The wire specs are in the fx-microprotocol repo: the core protocol and proxy wire in `docs/core-protocol.md`, the conversation record in `docs/segment-format.md`
- The harness's side (spawning, gates, the cores' behaviour) is in the fx-microharness repo's `docs/core-design.md`; its JSONL front end is in `docs/protocol.md` there
- This repo has no product backlog of its own: its items (titles prefixed `[micl]`) live in the suite's one backlog, fx-agents-arch's `docs/product-backlog/`; to add an item or change one, send `arch` a macromail with a title and a description, and arch files it --- never edit arch's backlog directly



## Releasing

The shared `ship` and `get-latest` skills give the steps; this repo supplies:

- **Version source:** `[workspace.package] version` in `Cargo.toml`; every crate inherits it
- **Binary to pack:** `fx-microclaude` only (`cargo build --release -p microclaude`), at the top level of the tarball; `fx-microclaude --version` from the staged copy must say the new version
- **Gate:** `.microspace/release-gate.toml`; `unsandboxed: true` (the `outside` profile) only when the seatbelt code changed
- **Extra checks, own steps:** none
- **After install:** the binary lands beside the installed `fx-microharness`, which finds its cores as siblings; running `fx-microharness --core claude` is the end-to-end test
