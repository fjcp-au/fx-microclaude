# Memory for fx-microclaude


- 2026-12-07: a bare `cargo nextest run --profile inside` in the sandbox fails tests that make a temp dir (`PermissionDenied` under `/var/folders/.../T/`); prefix `TMPDIR="$MICA_AGENT_TMP"`, or use `release-gate`
