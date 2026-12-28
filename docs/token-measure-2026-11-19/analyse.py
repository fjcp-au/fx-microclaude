"""Per-turn token use of the fx-agents conversations, and the fresh-conversation counterfactual.

Reads extract.py's JSONL; prints markdown tables. Read-only on everything.

usage: uv run python analyse.py EVENTS.jsonl
"""
import json
import statistics as st
import sys
from collections import defaultdict
from dataclasses import dataclass, field
from datetime import datetime, timedelta
from pathlib import Path

WINDOW_START = datetime.fromisoformat("2026-11-17T00:00:00+11:00")
MIHA_2_5_0   = datetime.fromisoformat("2026-11-19T13:27:00+11:00")
MIN_TURNS    = 6          # an agent with fewer main-conversation turns in the window is a one-off session
HOUR         = timedelta(hours=1)
# price of a token relative to an uncached input token (Anthropic's published ratios)
W_READ, W_WRITE_1H, W_INPUT, W_OUTPUT = 0.1, 2.0, 1.0, 5.0
CHARS_PER_TOKEN = 3.6
PREFIX_EXTRA    = 800     # Claude Code's own prompt and the tool list, beyond the system prompt text
REORIENT        = (0, 10_000, 25_000)   # tokens a fresh conversation might spend re-reading what history held


@dataclass
class Turn:
    agent:    str
    start:    datetime
    end:      datetime
    n:        int
    read:     int
    write:    int
    uncached: int
    out:      int
    mail:     bool
    text:     str
    gap_s:    float | None
    model:    str
    prefix:   int
    first:    int = 0
    cold:     bool = False
    after:    bool = False

    @property
    def prompt(self) -> int:
        return self.read + self.write + self.uncached

    @property
    def weighted(self) -> float:
        return W_READ * self.read + W_WRITE_1H * self.write + W_INPUT * self.uncached + W_OUTPUT * self.out


@dataclass
class Counterfactual:
    read:     float
    write:    float
    uncached: float
    out:      float

    @property
    def prompt(self) -> float:
        return self.read + self.write + self.uncached

    @property
    def weighted(self) -> float:
        return W_READ * self.read + W_WRITE_1H * self.write + W_INPUT * self.uncached + W_OUTPUT * self.out


def estimate_first_call(n: int, read: int, write: int, uncached: int) -> tuple[int, bool]:
    """The first call's prompt size from a turn's sums, and whether the turn began on a cold cache.

    A warm turn writes only what it adds, so the final prompt is the first plus (write + uncached);
    a cold one writes the whole first prompt too. Prompts grow linearly across the calls.
    """
    total, new = read + write + uncached, write + uncached
    if n <= 1:
        return total, read == 0
    mean = total / n
    if new > mean:
        return max(0, round(2 * mean - new)), True
    return max(0, round(mean - new / 2)), False


def load(path: Path) -> list[dict]:
    return [json.loads(line) for line in path.read_text(encoding="utf-8").splitlines()]


def ts(rec: dict) -> datetime:
    return datetime.fromisoformat(rec["ts"])


def prefix_tokens(chars: int) -> int:
    return round(chars / CHARS_PER_TOKEN) + PREFIX_EXTRA


def build_turns(events: list[dict]) -> dict[str, list[Turn]]:
    by_agent: dict[str, list[dict]] = defaultdict(list)
    for e in events:
        by_agent[e["_agent"]].append(e)
    turns: dict[str, list[Turn]] = {}
    for agent, evs in by_agent.items():
        evs.sort(key=ts)
        chars, model = 28_000, "?"
        adopted = None
        last_end: datetime | None = None
        inputs = [e for e in evs if e["event"] == "human-input"]
        out: list[Turn] = []
        for e in evs:
            match e["event"]:
                case "claude-session":
                    chars = e["system-prompt"]["chars"]
                    model = e.get("model", model)
                    if adopted is None and ts(e) >= MIHA_2_5_0:
                        adopted = ts(e)
                case "claude-result" if e["num_turns"] > 0:
                    u = e["usage"]
                    end = ts(e)
                    start = end - timedelta(milliseconds=e["duration_ms"])
                    lo = last_end or datetime.min.replace(tzinfo=end.tzinfo)
                    trigger = next((i for i in inputs if lo < ts(i) <= end), None)
                    text = (trigger or {}).get("text") or ""
                    mail = bool(trigger) and (trigger.get("origin") == "mail" or text.lower().startswith("check your macromail"))
                    t = Turn(agent=agent, start=start, end=end, n=e["num_turns"],
                             read=u.get("cache_read_input_tokens") or 0, write=u.get("cache_creation_input_tokens") or 0,
                             uncached=u.get("input_tokens") or 0, out=u.get("output_tokens") or 0, mail=mail, text=text,
                             gap_s=(start - last_end).total_seconds() if last_end else None,
                             model=model, prefix=prefix_tokens(chars), after=adopted is not None and end >= adopted)
                    t.first, t.cold = estimate_first_call(t.n, t.read, t.write, t.uncached)
                    t.first = max(t.first, t.prefix)
                    out.append(t)
                    last_end = end
        turns[agent] = [t for t in out if t.end >= WINDOW_START]
    return turns


def counterfactual(t: Turn, prefix_warm: bool, reorient: int) -> Counterfactual:
    """The same turn begun in a fresh conversation: the prefix and the request, then the same work."""
    request = round(len(t.text) / CHARS_PER_TOKEN)
    base = t.prefix + request
    new = max(0, t.write + t.uncached - (t.first if t.cold else 0))
    total = t.n * base + (t.prompt - t.n * t.first) + (t.n - 1) * reorient
    total = max(total, t.n * base)
    written = new + reorient + (0 if prefix_warm else base)
    uncached = min(t.uncached, total)
    return Counterfactual(read=max(0.0, total - written - uncached), write=written, uncached=uncached, out=t.out)


def prefix_warm_flags(ts_list: list[Turn]) -> list[bool]:
    """A fresh conversation's prefix is warm when the same agent made a call within the hour before."""
    flags, last_end = [], None
    for t in ts_list:
        flags.append(last_end is not None and t.start - last_end < HOUR)
        last_end = t.end
    return flags


def validate_estimator(events: list[dict]) -> list[tuple[str, int, int]]:
    """Turns of the micro core, whose per-call usage is logged, against estimate_first_call."""
    out = []
    by_agent: dict[str, list[dict]] = defaultdict(list)
    for e in events:
        if e["event"] in ("response", "human-input"):
            by_agent[e["_agent"]].append(e)
    for agent, evs in by_agent.items():
        evs.sort(key=ts)
        group: list[dict] = []
        for e in evs + [{"event": "human-input", "ts": "9999-01-01T00:00:00+00:00"}]:
            if e["event"] == "human-input":
                if len(group) >= 3:
                    u = [g["usage"] for g in group]
                    r, w, i = (sum(x.get(k) or 0 for x in u) for k in ("cache_read_input_tokens", "cache_creation_input_tokens", "input_tokens"))
                    est, _ = estimate_first_call(len(group), r, w, i)
                    out.append((agent, group[0]["usage"]["prompt_tokens"], est))
                group = []
            else:
                group.append(e)
    return out


def pct(a: float, b: float) -> str:
    return f"{100 * a / b:.0f}%" if b else "-"


def k(x: float) -> str:
    return f"{x / 1000:,.0f}k"


def m(x: float) -> str:
    return f"{x / 1e6:,.2f}M"


def table(headers: list[str], rows: list[list[str]]) -> str:
    widths = [max(len(h), *(len(r[i]) for r in rows)) if rows else len(h) for i, h in enumerate(headers)]
    def fmt(cells: list[str]) -> str:
        return "| " + " | ".join(c.rjust(w) if i else c.ljust(w) for i, (c, w) in enumerate(zip(cells, widths))) + " |"
    sep = "| " + " | ".join(("-" * w) if i == 0 else ("-" * (w - 1) + ":") for i, w in enumerate(widths)) + " |"
    return "\n".join([fmt(headers), sep, *(fmt(r) for r in rows)])


def per_turn_table(turns: dict[str, list[Turn]]) -> str:
    rows = []
    for agent, ts_ in sorted(turns.items(), key=lambda kv: -sum(t.prompt for t in kv[1])):
        if len(ts_) < MIN_TURNS:
            continue
        calls = sum(t.n for t in ts_)
        rows.append([agent, ts_[0].model, str(len(ts_)), str(calls), f"{calls / len(ts_):.0f}",
                     k(st.median(t.first for t in ts_)), k(st.mean(t.prompt / t.n for t in ts_)),
                     k(st.mean(t.read for t in ts_)), k(st.mean(t.write for t in ts_)), f"{st.mean(t.uncached for t in ts_):.0f}",
                     k(st.mean(t.out for t in ts_)), k(ts_[0].prefix)])
    return table(["agent", "model", "turns", "calls", "calls/turn", "first-call ctx (median)", "avg prompt/call",
                  "read/turn", "write/turn", "uncached/turn", "out/turn", "prefix"], rows)


def counterfactual_tables(turns: dict[str, list[Turn]]) -> tuple[str, str, str]:
    totals: dict[int, dict[str, list[float]]] = {r: defaultdict(lambda: [0.0] * 6) for r in REORIENT}
    detail: dict[str, dict[str, float]] = {}
    for agent, ts_ in turns.items():
        if len(ts_) < MIN_TURNS:
            continue
        warm = prefix_warm_flags(ts_)
        sel = [(t, w) for t, w in zip(ts_, warm) if t.mail]
        if not sel:
            continue
        act = [sum(getattr(t, f) for t, _ in sel) for f in ("read", "write", "uncached", "out")]
        d = {"turns": len(sel), "calls": sum(t.n for t, _ in sel), "act_prompt": sum(t.prompt for t, _ in sel),
             "act_w": sum(t.weighted for t, _ in sel), "all_prompt": sum(t.prompt for t in ts_), "all_w": sum(t.weighted for t in ts_),
             "cold_actual": sum(1 for t, _ in sel if t.cold), "cold_fresh": sum(1 for _, w in sel if not w),
             "first": st.median(t.first for t, _ in sel)}
        for r in REORIENT:
            cf = [counterfactual(t, w, r) for t, w in sel]
            d[f"cf_prompt_{r}"] = sum(c.prompt for c in cf)
            d[f"cf_w_{r}"] = sum(c.weighted for c in cf)
            d[f"cf_read_{r}"] = sum(c.read for c in cf)
            d[f"cf_write_{r}"] = sum(c.write for c in cf)
            d[f"cf_out_{r}"] = sum(c.out for c in cf)
        d["act_read"], d["act_write"], d["act_unc"], d["act_out"] = act
        detail[agent] = d
    rows = []
    for agent, d in sorted(detail.items(), key=lambda kv: -kv[1]["act_prompt"]):
        rows.append([agent, str(d["turns"]), str(d["calls"]), k(d["first"]), m(d["act_prompt"]), m(d["cf_prompt_0"]), pct(d["cf_prompt_0"], d["act_prompt"]),
                     pct(d["cf_prompt_10000"], d["act_prompt"]), pct(d["cf_prompt_25000"], d["act_prompt"]),
                     pct(d["cf_w_0"], d["act_w"]), pct(d["cf_w_10000"], d["act_w"]), pct(d["cf_w_25000"], d["act_w"])])
    tot = defaultdict(float)
    for d in detail.values():
        for key, v in d.items():
            if key != "first":
                tot[key] += v
    rows.append(["**all**", str(int(tot["turns"])), str(int(tot["calls"])), "", m(tot["act_prompt"]), m(tot["cf_prompt_0"]), pct(tot["cf_prompt_0"], tot["act_prompt"]),
                 pct(tot["cf_prompt_10000"], tot["act_prompt"]), pct(tot["cf_prompt_25000"], tot["act_prompt"]),
                 pct(tot["cf_w_0"], tot["act_w"]), pct(tot["cf_w_10000"], tot["act_w"]), pct(tot["cf_w_25000"], tot["act_w"])])
    main = table(["agent", "mail turns", "calls", "first-call ctx", "actual prompt", "fresh prompt (r=0)", "fresh/actual", "r=10k", "r=25k",
                  "weighted r=0", "weighted r=10k", "weighted r=25k"], rows)
    comp = []
    for label, key in (("cache reads", "read"), ("cache writes", "write"), ("output", "out")):
        comp.append([label, m(tot[f"act_{key}"]), m(tot[f"cf_{key}_0"]), m(tot[f"cf_{key}_10000"]), m(tot[f"cf_{key}_25000"])])
    breakdown = table(["mail turns, all agents", "actual", "fresh r=0", "fresh r=10k", "fresh r=25k"], comp)
    share = table(["all agents", "value"], [
        ["mail turns' share of all prompt tokens", pct(tot["act_prompt"], tot["all_prompt"])],
        ["mail turns' share of all weighted cost", pct(tot["act_w"], tot["all_w"])],
        ["mail turns that began on a cold cache (estimated)", f"{int(tot['cold_actual'])} of {int(tot['turns'])}"],
        ["fresh conversations whose prefix would be cold", f"{int(tot['cold_fresh'])} of {int(tot['turns'])}"],
        ["weighted saving at r=0, of all agents' total", pct(tot["act_w"] - tot["cf_w_0"], tot["all_w"])],
        ["weighted saving at r=10k, of all agents' total", pct(tot["act_w"] - tot["cf_w_10000"], tot["all_w"])],
        ["weighted saving at r=25k, of all agents' total", pct(tot["act_w"] - tot["cf_w_25000"], tot["all_w"])],
    ])
    return main, breakdown, share


def warmth_table(turns: dict[str, list[Turn]]) -> str:
    rows = []
    for agent, ts_ in sorted(turns.items(), key=lambda kv: -len(kv[1])):
        if len(ts_) < MIN_TURNS:
            continue
        gaps = [t.gap_s for t in ts_ if t.gap_s is not None and t.gap_s >= 0]
        over_hour = sum(1 for g in gaps if g > 3600)
        cold = sum(1 for t in ts_ if t.cold)
        cold_cost = sum(t.first for t in ts_ if t.cold)
        rows.append([agent, str(len(ts_)), f"{st.median(gaps) / 60:.0f} min", f"{sorted(gaps)[int(0.9 * (len(gaps) - 1))] / 60:.0f} min",
                     pct(over_hour, len(gaps)), str(cold), pct(cold, len(ts_)), m(cold_cost)])
    return table(["agent", "turns", "median gap", "p90 gap", "gaps > 1 h", "cold first calls", "of turns", "tokens rewritten by them"], rows)


def phase_table(turns: dict[str, list[Turn]]) -> str:
    rows = []
    for label, flag in (("before miha 2.5.0", False), ("after miha 2.5.0", True)):
        ts_ = [t for tl in turns.values() if len(tl) >= MIN_TURNS for t in tl if t.after == flag]
        if not ts_:
            continue
        calls = sum(t.n for t in ts_)
        rows.append([label, str(len(ts_)), str(calls), f"{calls / len(ts_):.0f}", k(st.median(t.first for t in ts_)), k(max(t.first for t in ts_)),
                     k(sum(t.prompt for t in ts_) / calls), k(st.mean(t.read for t in ts_)), k(st.mean(t.write for t in ts_)),
                     pct(sum(1 for t in ts_ if t.cold), len(ts_))])
    return table(["phase", "turns", "calls", "calls/turn", "first-call ctx (median)", "(max)", "avg prompt/call", "read/turn", "write/turn", "cold"], rows)


def compaction_tables(events: list[dict]) -> tuple[str, str]:
    kinds = ("claude-compacted", "compacted", "compaction", "idle-compact")
    count: dict[str, dict[str, list[int]]] = defaultdict(lambda: {kind: [0, 0] for kind in kinds})
    sizes: list[tuple[str, str, int, int, bool]] = []
    for e in events:
        if e["event"] not in kinds or ts(e) < WINDOW_START:
            continue
        count[e["_agent"]][e["event"]][ts(e) >= MIHA_2_5_0] += 1
        if e["event"] == "compacted":
            sizes.append((e["_agent"], e["ts"][5:16], e["pre_tokens"], e["post_tokens"], bool(e.get("mid_turn"))))
        if e["event"] == "compaction":
            sizes.append((e["_agent"], e["ts"][5:16], e["prompt_tokens"], e["to_tokens"], False))
    rows = []
    for agent, c in sorted(count.items(), key=lambda kv: -sum(sum(v) for v in kv[1].values())):
        if sum(sum(v) for v in c.values()) < 2:
            continue
        rows.append([agent] + [f"{c[kind][0]} / {c[kind][1]}" for kind in kinds])
    tot = [sum(c[kind][0] for c in count.values()) for kind in kinds], [sum(c[kind][1] for c in count.values()) for kind in kinds]
    rows.append(["**all**"] + [f"{a} / {b}" for a, b in zip(*tot)])
    t1 = table(["agent (before / after miha 2.5.0)", "claude-core compactions", "harness compactions", "micro-core compactions", "idle compactions"], rows)
    rows2 = []
    for label, pick in (("mid-turn", lambda s: s[4]), ("between turns", lambda s: not s[4])):
        sel = [s for s in sizes if pick(s)]
        if sel:
            rows2.append([label, str(len(sel)), k(st.median(s[2] for s in sel)), k(min(s[2] for s in sel)), k(max(s[2] for s in sel)),
                          k(st.median(s[3] for s in sel)), k(max(s[3] for s in sel))])
    return t1, table(["harness compactions", "count", "median before", "min before", "max before", "median after", "max after"], rows2)


def main() -> None:
    events = load(Path(sys.argv[1]))
    turns = build_turns(events)
    full = {a: t for a, t in turns.items() if len(t) >= MIN_TURNS}
    small = {a: t for a, t in turns.items() if 0 < len(t) < MIN_TURNS}
    print("## Estimator check (micro-core turns with per-call usage)\n")
    val = validate_estimator(events)
    err = [abs(est - true) / true for _, true, est in val if true]
    print(f"{len(val)} turns; median absolute error {100 * st.median(err):.0f}%, p90 {100 * sorted(err)[int(0.9 * (len(err) - 1))]:.0f}%\n")
    print("## Per turn\n")
    print(per_turn_table(full), "\n")
    print("## One-off sessions: turns and prompt tokens\n")
    print(table(["session", "turns", "calls", "prompt tokens"], [[a, str(len(t)), str(sum(x.n for x in t)), m(sum(x.prompt for x in t))] for a, t in sorted(small.items())]), "\n")
    print("## Phase\n")
    print(phase_table(turns), "\n")
    main_t, breakdown, share = counterfactual_tables(turns)
    print("## Counterfactual\n")
    print(main_t, "\n")
    print(breakdown, "\n")
    print(share, "\n")
    print("## Warmth\n")
    print(warmth_table(turns), "\n")
    print("## Compactions\n")
    t1, t2 = compaction_tables(events)
    print(t1, "\n")
    print(t2, "\n")
    prefix_rows = []
    for agent, ts_ in sorted(full.items()):
        mail = [t.first for t in ts_ if t.mail]
        med = st.median(mail) if mail else 0
        prefix_rows.append([agent, k(ts_[0].prefix), k(med), k(med - ts_[0].prefix), pct(ts_[0].prefix, med)])
    print("## Prefix\n")
    print(table(["agent", "prefix (estimated)", "median first-call context, mail turns", "history in it", "prefix share"], prefix_rows))


if __name__ == "__main__":
    main()
