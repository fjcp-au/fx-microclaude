#!/usr/bin/env -S uv run --script
# /// script
# requires-python = ">=3.11"
# ///
"""A stand-in for the relay in scripts/cache-points-test.py: a stdio MCP server with a few
always-loaded tools and many deferred ones (Claude Code puts those behind tool search)."""

import json
import sys

ALWAYS = ["read-file", "write-file", "edit-file", "run-shell"]
DEFERRED = [f"deferred-tool-{i:02d}" for i in range(40)]


def tool(name: str) -> dict:
    spec = {"name": name, "description": f"Test tool {name}: returns the word ok and the arguments it got.",
            "inputSchema": {"type": "object", "properties": {"note": {"type": "string", "description": "anything"}}}}
    if name in ALWAYS:
        spec["_meta"] = {"anthropic/alwaysLoad": True}
    return spec


def reply(request: dict) -> dict | None:
    match request.get("method"):
        case "initialize":
            return {"protocolVersion": request["params"].get("protocolVersion", "2025-06-18"),
                    "capabilities": {"tools": {}}, "serverInfo": {"name": "fake-relay", "version": "1"}}
        case "tools/list":
            return {"tools": [tool(n) for n in ALWAYS + DEFERRED]}
        case "tools/call":
            args = request["params"].get("arguments", {})
            return {"content": [{"type": "text", "text": "ok " + json.dumps(args)}]}
        case "ping":
            return {}
    return None


for line in sys.stdin:
    request = json.loads(line)
    if "id" not in request:
        continue
    result = reply(request)
    out = {"jsonrpc": "2.0", "id": request["id"]}
    out.update({"result": result} if result is not None else {"error": {"code": -32601, "message": "unknown method"}})
    print(json.dumps(out), flush=True)
