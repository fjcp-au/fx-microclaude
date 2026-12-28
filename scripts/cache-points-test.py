#!/usr/bin/env -S uv run --script
# /// script
# requires-python = ">=3.11"
# ///
"""Does Claude Code keep the cache points we put on a first message? (112645, step 1)

Drives `claude -p --input-format stream-json` the way fx-microclaude does (same
flags), with a real agent's first message rebuilt in the new order and layout:

- block 1: the shared instruction pieces (group 1), marked `cache_control`
- block 2: the role's pieces and all memory (group 2), marked `cache_control`
- the task text, then the lines (`[session: ...]`, `[agent: ...]`, `[now: ...]`)

Three sessions, one after the other, in one work dir:

1. a designer's: writes both groups
2. another designer's (own task and `[agent]` line): should read both groups
3. a reviewer's: should read group 1; then a long run of turns in it (default 20,
   several with a tool call, one loading a deferred tool through tool search), so
   Claude Code's own points pile up

Each source is an agent's `conversation/segments/*.jsonl`: its first `user` entry
holds the `instructions` pieces and the `context` lines.

Run:  uv run scripts/cache-points-test.py --designer-a A.jsonl --designer-b B.jsonl \
          --reviewer R.jsonl --mcp-config MCP.json --deferred-tool NAME [--points 1]

It makes real model calls on the logged-in account (about 25 turns), so ask before
running it. Output: a table, and a JSON report (`--report`). Exit 0 on pass, 1 on fail.
"""

import argparse
import json
import queue
import subprocess
import sys
import tempfile
import threading
import time
import uuid
from pathlib import Path

CACHE_CONTROL = {"type": "ephemeral", "ttl": "1h"}
TOOL_SEARCH = "ToolSearch"
SYSTEM_PROMPT = "You are an agent of a test harness. Follow the instructions in the message. Keep every reply to one short sentence."
TURN_TIMEOUT = 300


def first_user_entry(path: Path) -> dict:
    for line in path.read_text().splitlines():
        entry = json.loads(line)
        if entry.get("kind") == "user" and entry.get("instructions"):
            return entry
    sys.exit(f"{path}: no user entry with instructions")


def group_of(piece: dict) -> int:
    """1 shared, 2 role and memory (the design's grouping, by piece id)"""
    pid = piece["id"]
    return 2 if ":roles:" in pid or "MEMORY" in pid else 1


def block(pieces: list[dict]) -> str:
    """one whole `<turn-context>` block of pieces"""
    out = ["<turn-context>"]
    for p in pieces:
        attrs = f'id="{p["id"]}" level="{p["level"]}" path="{p["path"]}"'
        out.append(f'<instructions {attrs}>\n{p["text"]}\n</instructions id="{p["id"]}">')
    out.append("</turn-context>")
    return "\n".join(out)


def first_message(path: Path, points: int) -> tuple[list[dict], dict]:
    """the content blocks of a rebuilt first message, and the sizes of its parts"""
    entry = first_user_entry(path)
    pieces = [p for p in entry["instructions"] if not p.get("diff")]
    content = []
    sizes = {}
    for n in (1, 2):
        text = block([p for p in pieces if group_of(p) == n])
        item = {"type": "text", "text": text}
        if n <= points:
            item["cache_control"] = CACHE_CONTROL
        content.append(item)
        sizes[f"group{n}_chars"] = len(text)
    content.append({"type": "text", "text": entry["text"]})
    lines = entry.get("context")
    if lines:
        content.append({"type": "text", "text": f"<turn-context>\n{lines}\n</turn-context>"})
    return content, sizes


def usage_figures(usage) -> dict:
    u = usage or {}
    cc = u.get("cache_creation") or {}
    return {"input": u.get("input_tokens", 0), "read": u.get("cache_read_input_tokens", 0),
            "write": u.get("cache_creation_input_tokens", 0),
            "write_1h": cc.get("ephemeral_1h_input_tokens"), "write_5m": cc.get("ephemeral_5m_input_tokens")}


class Claude:
    """one `claude -p` process in stream-json, argv as microclaude's `claude_argv`"""

    def __init__(self, args, session: str):
        argv = [args.claude, "-p", "--input-format", "stream-json", "--output-format", "stream-json",
                "--verbose", "--include-partial-messages", "--tools", TOOL_SEARCH, "--setting-sources", "",
                "--strict-mcp-config", "--mcp-config", args.mcp_config or '{"mcpServers":{}}',
                "--allowedTools", f"mcp__{args.server},{TOOL_SEARCH}",
                "--system-prompt", args.system_prompt, "--system-prompt-snapshot", "off"]
        if args.model:
            argv += ["--model", args.model]
        argv += ["--effort", args.effort, "--session-id", session]
        self.proc = subprocess.Popen(argv, stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
                                     text=True, cwd=args.cwd)
        self.lines: queue.Queue = queue.Queue()
        self.stderr: list[str] = []
        threading.Thread(target=self._read, daemon=True).start()
        threading.Thread(target=lambda: self.stderr.extend(self.proc.stderr), daemon=True).start()

    def _read(self):
        for line in self.proc.stdout:
            self.lines.put(line)
        self.lines.put(None)

    def turn(self, content) -> dict:
        """send one user message; the turn's figures once its `result` comes"""
        message = {"type": "user", "message": {"role": "user", "content": content}}
        self.proc.stdin.write(json.dumps(message) + "\n")
        self.proc.stdin.flush()
        first_usage = None
        seen = set()
        deadline = time.time() + TURN_TIMEOUT
        while True:
            try:
                line = self.lines.get(timeout=max(1, deadline - time.time()))
            except queue.Empty:
                return {"error": "timeout", "calls": len(seen)}
            if line is None:
                return {"error": "claude exited: " + "".join(self.stderr)[-500:], "calls": len(seen)}
            try:
                event = json.loads(line)
            except ValueError:
                continue
            if event.get("type") == "assistant":
                msg = event.get("message", {})
                if msg.get("id") not in seen:
                    seen.add(msg.get("id"))
                    if first_usage is None and msg.get("usage"):
                        first_usage = msg["usage"]
            elif event.get("type") == "result":
                text = event.get("result") or ""
                out = {"calls": len(seen), "first": usage_figures(first_usage), "total": usage_figures(event.get("usage")),
                       "reply": text[:120]}
                err = "".join(self.stderr)
                if "cache_control" in text or "cache_control" in err:
                    out["error"] = (text or err)[:500]
                    out["refused"] = True
                elif event.get("is_error"):
                    out["error"] = text[:500] or "is_error"
                return out

    def close(self):
        try:
            self.proc.stdin.close()
            self.proc.wait(timeout=20)
        except Exception:
            self.proc.kill()


def long_turns(args) -> list[tuple[str, str]]:
    """(kind, prompt): plain turns, a tool call every 4th, one tool-search load of a deferred tool"""
    turns = []
    for i in range(args.turns):
        if i == args.turns // 2 and args.deferred_tool:
            turns.append(("deferred", f"Use ToolSearch with the query select:{args.deferred_tool} to load that tool, then call it "
                                      f"once with {args.deferred_args}. Reply with one word."))
        elif i % 4 == 3:
            turns.append(("tool", "Use ToolSearch with the query 'select:Read' once, then reply with one word."))
        else:
            turns.append(("plain", f"Turn {i + 1}: reply with the number {i + 1} and nothing else."))
    return turns


def failure(label: str, result: dict) -> str:
    return f"{label}: {result['error']}" + (" (cache_control refused)" if result.get("refused") else "")


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__.split("\n")[0])
    ap.add_argument("--designer-a", type=Path, required=True, help="segments file of a designer (session 1)")
    ap.add_argument("--designer-b", type=Path, required=True, help="segments file of another designer (session 2)")
    ap.add_argument("--reviewer", type=Path, required=True, help="segments file of a reviewer (session 3)")
    ap.add_argument("--points", type=int, default=2, choices=(0, 1, 2), help="how many group blocks carry cache_control")
    ap.add_argument("--claude", default="claude")
    ap.add_argument("--model", default=None)
    ap.add_argument("--effort", default="low")
    ap.add_argument("--mcp-config", default=None, help="the MCP config microclaude would pass (the relay); none: no MCP tools")
    ap.add_argument("--server", default="mica", help="the MCP server's name, for --allowedTools")
    ap.add_argument("--deferred-tool", default=None, help="a deferred MCP tool for the tool-search turn")
    ap.add_argument("--deferred-args", default="no arguments")
    ap.add_argument("--system-prompt", default=SYSTEM_PROMPT, help="the same for all three sessions")
    ap.add_argument("--turns", type=int, default=20, help="extra turns in session 3")
    ap.add_argument("--cwd", default=None, help="the work dir for every session (default: a fresh temp dir)")
    ap.add_argument("--baseline", type=int, default=10000, help="the tokens read from cache today (Claude Code's own)")
    ap.add_argument("--gain-b", type=int, default=19000, help="expected extra read by session 2")
    ap.add_argument("--gain-c", type=int, default=15000, help="expected extra read by session 3")
    ap.add_argument("--tolerance", type=float, default=0.8, help="the share of an expected gain that passes")
    ap.add_argument("--report", type=Path, default=None, help="write the JSON report here")
    args = ap.parse_args()
    if not args.deferred_tool:
        print("note: no --deferred-tool, so the tool-search load turn is skipped", file=sys.stderr)
    if args.cwd is None:
        args.cwd = tempfile.mkdtemp(prefix="cache-points-")

    report = {"points": args.points, "cwd": args.cwd, "sessions": [], "long": [], "failures": []}
    order = [("A designer", args.designer_a), ("B designer", args.designer_b), ("C reviewer", args.reviewer)]
    claude = None
    for name, path in order:
        content, sizes = first_message(path, args.points)
        if claude:
            claude.close()
        claude = Claude(args, str(uuid.uuid4()))
        result = claude.turn(content)
        result.update(name=name, **sizes)
        report["sessions"].append(result)
        if result.get("error"):
            report["failures"].append(failure(name, result))
            break

    if not report["failures"]:
        for i, (kind, prompt) in enumerate(long_turns(args)):
            result = claude.turn(prompt)
            result.update(turn=i + 1, kind=kind)
            report["long"].append(result)
            if result.get("error"):
                report["failures"].append(failure(f"long turn {i + 1} ({kind})", result))
                break
    if claude:
        claude.close()

    # pass: nothing refused, and sessions 2 and 3 read their gains over the baseline
    s = report["sessions"]
    if len(s) == 3 and not report["failures"] and args.points > 0:
        # with 1 point only group 1 is shared: B and C must read more than A did
        gains = ((s[1], args.gain_b), (s[2], args.gain_c)) if args.points == 2 else ((s[1], 0), (s[2], 0))
        for res, gain in gains:
            need = max(args.baseline * (args.points == 2), s[0]["first"]["read"] + 1) + gain * args.tolerance
            read = res["first"]["read"]
            if read < need:
                report["failures"].append(f"{res['name']}: first call read {read}, wanted at least {need:.0f}")
    report["pass"] = not report["failures"]

    print(f"points marked: {args.points}; work dir: {args.cwd}")
    print(f"{'session':<12}{'input':>8}{'read':>8}{'write':>8}{'w 1h':>8}{'w 5m':>8}{'calls':>6}{'g1 chars':>10}{'g2 chars':>10}")
    for r in s:
        f = r.get("first", {})
        print(f"{r['name']:<12}{f.get('input', '-'):>8}{f.get('read', '-'):>8}{f.get('write', '-'):>8}"
              f"{str(f.get('write_1h', '-')):>8}{str(f.get('write_5m', '-')):>8}{r['calls']:>6}"
              f"{r['group1_chars']:>10}{r['group2_chars']:>10}")
    if report["long"]:
        ok = [r for r in report["long"] if not r.get("error")]
        deferred = any(r["kind"] == "deferred" for r in ok)
        print(f"long session: {len(ok)}/{len(report['long'])} turns ok; deferred-tool turn: {'ok' if deferred else 'not run or failed'}")
        print("turn kind       read   write  calls")
        for r in report["long"]:
            f = r.get("first", {})
            print(f"{r['turn']:>4} {r['kind']:<9}{f.get('read', '-'):>7}{f.get('write', '-'):>8}{r['calls']:>7}"
                  + (f"  ERROR {r['error'][:80]}" if r.get("error") else ""))
    print("PASS" if report["pass"] else "FAIL: " + "; ".join(report["failures"]))
    if args.report:
        args.report.write_text(json.dumps(report, indent=2))
    return 0 if report["pass"] else 1


if __name__ == "__main__":
    sys.exit(main())
