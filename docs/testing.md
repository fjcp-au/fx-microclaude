# Testing

Where the tests run: inside the sandbox, or outside it.

## Two profiles

- `.config/nextest.toml` has two profiles, both inheriting `ci` (its timeouts), that partition the tests by name
- **`inside`:** every test but the outside ones; the plain `release-gate` runs it inside the sandbox, with no prompt
- **`outside`:** the tests that must run outside the sandbox; `release-gate` with `unsandboxed: true` runs it, behind the human's y/N
- the name of an outside test starts with `outside_` (a `test(/(^|::)outside_/)` filter picks it out of every test binary); both profiles' filters are that one regex and its negation, so a test is in exactly one
- **On GitHub:** `.github/workflows/ci.yml` runs both profiles, one after the other, on a macOS runner (no sandbox there, so the outside tests run too); it is started by hand from the Actions tab, never on a push
- `.microspace/release-gate.toml` names the profiles (`inside-profile`, `outside-profile`); the gate itself fails a call when a test is in neither profile and warns when one is in both
- by hand: `cargo nextest list --workspace --profile inside` and `--profile outside` list the two sets; together they are the whole suite

## Debug info

- the workspace `Cargo.toml` sets `[profile.dev] debug = "line-tables-only"` and `[profile.dev.package."*"] debug = false`, so the cargo cache stays small; the test profile inherits dev, and backtraces keep file and line


## What runs inside the sandbox

- the serve tests, which run the built core against a stub `claude` (a shell script) over its pipes and Unix sockets under `tmp/`
- the login tests, with a stub login
- the unit tests of the translation, session and seatbelt-profile code
- the extra-usage spend (`spend.rs`): its tests run a fake `curl` (a shell script) and a fixture login with a marker token, and check that the token appears only on curl's stdin; `serve::the_extra_usage_spend_is_fetched_once_and_sent_by_every_core` runs it through the built core

## Tests that run outside the sandbox

| Test                                                   | Why                                                                                                       |
| ------------------------------------------------------ | --------------------------------------------------------------------------------------------------------- |
| `serve::outside_claude_runs_in_the_seatbelt`           | the core wraps its `claude` in `sandbox-exec`, and the sandbox refuses a nested one                       |
| `sandbox::tests::outside_seatbelt_accepts_the_profile` | runs `sandbox-exec -p PROFILE /usr/bin/true`: `sandbox_apply: Operation not permitted` inside the sandbox |

- **`serve::outside_claude_runs_in_the_seatbelt` is also the start test of the shipped binary** (122617): it starts the built core as the harness does, under the real seatbelt, and checks ready, one turn and a clean exit
  - the core reads no config file, so there is no fixture to keep current with a dependency pin

- **The tests that build a fake `home/.claude/projects`** also run outside: the sandbox refuses to create a path named `.claude`, and Claude's store has that fixed name
  - `serve`: `outside_a_resumed_claude_is_caught_up_on_another_core_s_turns`, `outside_a_plain_resume_gives_claude_only_the_new_message`
  - `login`: every `outside_` test (the fake `claude` writes the store)
  - `main.rs` tests: `outside_claude_s_store_names_its_sessions_by_cwd`, `outside_a_session_lost_from_claude_s_store_is_replaced`

`spend::tests::outside_live_usage_spend_fetch` is ignored, so neither profile runs it. It makes one real fetch of the usage endpoint with the keychain login and prints the status, the response's shape and the decoded figures, never the token: run it by hand on a Mac with a Claude login (CI has none, so it never runs there), when the endpoint's shape needs checking against mitp's fixtures:

```bash
cargo nextest run --profile ci --run-ignored only -E 'test(outside_live_usage_spend)' --no-capture
```

`serve::outside_claude_resumes_a_session_through_a_symlinked_projects_directory` is ignored too. The Claude accounts rest on one assumption: Claude Code follows a `projects` symlink and resumes there a session first written under another config directory. The test makes one real request with the logged-in default account (a session in a temp directory), then resumes it under a temp `CLAUDE_CONFIG_DIR` whose `projects` links to `~/.claude/projects`: the session must be found (the run then fails to log in, which is the answer; no credentials are copied); a control with no link must say "No conversation found". It removes the session it made. Run it once by hand, outside the sandbox:

```bash
cargo nextest run --profile ci --run-ignored only -E 'test(outside_claude_resumes_a_session)' --no-capture
```

Writing a new test: if it nests `sandbox-exec`, binds a TCP port, needs a pty or launches an app, start its name with `outside_`; otherwise it runs inside the sandbox. Never name a module `outside_*`: the regex matches a module segment too, and the whole module would go outside the sandbox.
