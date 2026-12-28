"""Pull the token-relevant events out of the fx-agents session logs.

Read-only on the logs. Writes one JSON line per selected log entry, for
analyse.py. No YAML parser: the entries are scanned line by line, because
the logs are hundreds of megabytes and the fields wanted are plain scalars.

usage: uv run python extract.py LOGDIR OUT.jsonl SINCE
  SINCE: a timestamp prefix such as 2026-11-16; older entries are dropped
"""
import json
import re
import sys
from pathlib import Path

WANTED = {
    "claude-session", "claude-init", "human-input", "claude-result",
    "claude-compacted", "compacted", "compaction", "idle-compact",
    "claude-threshold", "core", "response", "in-context", "api-error",
    "claude-caught-up", "interrupt",
}
# a main conversation's log: <repo>-<yyyy-mm-dd-hhmmss+zone>-<agent>.yaml
MAIN = re.compile(r"^(?P<repo>.+?)-(?P<conv>20\d\d-\d\d-\d\d-\d{6}\+\d{4})-(?P<agent>[a-z0-9-]+)\.yaml$")
KEY = re.compile(r"^( *)([A-Za-z_][A-Za-z0-9_-]*):(?: (.*))?$")
BLOCK = re.compile(r"^[|>][+-]?\d?[+-]?$")


def scalar(text):
    """A YAML plain or quoted scalar, as a number, bool, null or string."""
    t = text.strip()
    if t in ("null", "~", ""):
        return None
    if t in ("true", "false"):
        return t == "true"
    if len(t) >= 2 and t[0] == t[-1] and t[0] in "'\"":
        return t[1:-1].replace("''", "'")
    for cast in (int, float):
        try:
            return cast(t)
        except ValueError:
            pass
    return t


def parse_entry(lines):
    """The entry's scalars as a nested dict; a block scalar's body is skipped."""
    out = {}
    stack = [(-1, out)]
    block = None  # indent of the key whose block scalar is being skipped
    for line in lines:
        if not line.strip():
            continue
        indent = len(line) - len(line.lstrip(" "))
        if block is not None:
            if indent > block:
                continue
            block = None
        m = KEY.match(line)
        if not m:
            continue
        ind, key, val = len(m.group(1)), m.group(2), m.group(3)
        while stack and stack[-1][0] >= ind:
            stack.pop()
        parent = stack[-1][1]
        if val is None:
            child = {}
            parent[key] = child
            stack.append((ind, child))
        elif BLOCK.match(val.strip()):
            parent[key] = ""
            block = ind
        else:
            parent[key] = scalar(val)
    return out.get("log-entry", out)


def entries(path):
    """Yield the lines of each log entry whose event is wanted."""
    cur, event = None, None
    with open(path, "r", errors="replace") as f:
        for raw in f:
            line = raw.rstrip("\n")
            if line == "---":
                if cur is not None and event in WANTED:
                    yield cur
                cur, event = [], None
                continue
            if cur is None:
                continue
            if event is None and line.startswith("  event: "):
                event = line[9:].strip()
            if event is None or event in WANTED:
                cur.append(line)
            # an unwanted entry's body is dropped; the next --- resets
    if cur is not None and event in WANTED:
        yield cur


def main():
    logdir, out, since = Path(sys.argv[1]), Path(sys.argv[2]), sys.argv[3]
    n = 0
    with open(out, "w") as w:
        for path in sorted(logdir.glob("*.yaml")):
            m = MAIN.match(path.name)
            if not m:
                continue
            for lines in entries(path):
                rec = parse_entry(lines)
                if (rec.get("ts") or "") < since:
                    continue
                rec["_repo"], rec["_agent"], rec["_conv"] = m.group("repo"), m.group("agent"), m.group("conv")
                w.write(json.dumps(rec, default=str) + "\n")
                n += 1
    print(f"{n} entries -> {out}")


if __name__ == "__main__":
    main()
