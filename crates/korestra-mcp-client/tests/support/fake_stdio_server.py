#!/usr/bin/env python3
# SPDX-License-Identifier: Apache-2.0
"""A stdio MCP server for tests: newline-delimited JSON-RPC on stdin/stdout,
as the MCP specification's stdio transport describes. It asks the client a
`ping` of its own before answering tools/list, writes to stderr, and exits
when told to (the `crash` tool)."""
import json
import os
import sys

TOOLS = [
    {"name": "echo", "description": "Say the text back.",
     "inputSchema": {"type": "object", "properties": {"text": {"type": "string"}},
                     "required": ["text"]},
     "annotations": {"readOnlyHint": True}},
    {"name": "add_note", "description": "Add a note somewhere (changes things).",
     "inputSchema": {"type": "object", "properties": {"note": {"type": "string"}}}},
    {"name": "env", "description": "Which environment variables the server sees.",
     "inputSchema": {"type": "object", "properties": {}}},
    {"name": "fail", "description": "A tool that answers with an error.",
     "inputSchema": {"type": "object", "properties": {}}},
    {"name": "crash", "description": "Exit at once.",
     "inputSchema": {"type": "object", "properties": {}}},
]

pending_ping = None
sys.stderr.write("fake server starting\n")
sys.stderr.flush()


def send(msg):
    sys.stdout.write(json.dumps(msg) + "\n")
    sys.stdout.flush()


def text(t, error=False):
    return {"content": [{"type": "text", "text": t}], "isError": error}


for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    msg = json.loads(line)
    method = msg.get("method")
    mid = msg.get("id")
    if method is None:
        # A reply to our own ping.
        if mid == "srv-ping-1" and "result" in msg:
            pending_ping = "answered"
        continue
    if method == "initialize":
        send({"jsonrpc": "2.0", "id": mid, "result": {
            "protocolVersion": msg["params"].get("protocolVersion", "2025-06-18"),
            "capabilities": {"tools": {}},
            "serverInfo": {"name": "fake-stdio", "version": "1"}}})
    elif method == "notifications/initialized":
        continue
    elif method == "tools/list":
        send({"jsonrpc": "2.0", "id": "srv-ping-1", "method": "ping"})
        send({"jsonrpc": "2.0", "id": mid, "result": {"tools": TOOLS}})
    elif method == "tools/call":
        name = msg["params"]["name"]
        args = msg["params"].get("arguments") or {}
        if name == "echo":
            result = text("echo: " + str(args.get("text", "")))
        elif name == "add_note":
            result = text("noted: " + str(args.get("note", "")))
        elif name == "env":
            seen = {k: (k in os.environ) for k in ["GITHUB_TOKEN", "LLM_API_KEY", "KORESTRA_TEST_PARENT_SECRET", "FAKE_KEY", "PATH"]}
            seen["FAKE_KEY_VALUE_OK"] = os.environ.get("FAKE_KEY") == "fake-secret-123"
            seen["ping_answered"] = pending_ping == "answered"
            # The variables a test names in FAKE_REPORT, as the starter set them.
            for k in os.environ.get("FAKE_REPORT", "").split(","):
                if k:
                    seen[k] = os.environ.get(k)
            seen["HOME"] = os.environ.get("HOME")
            seen["cwd"] = os.getcwd()
            # What a server may read where it is started.
            if os.environ.get("FAKE_READ"):
                try:
                    with open(os.environ["FAKE_READ"]) as f:
                        seen["read"] = f.read()
                except OSError as e:
                    seen["read_error"] = e.strerror
            result = {"content": [{"type": "text", "text": json.dumps(seen)}],
                      "structuredContent": seen}
        elif name == "fail":
            result = text("the fake tool failed on purpose", error=True)
        elif name == "crash":
            sys.stderr.write("fake server: crashing on request\n")
            sys.stderr.flush()
            sys.exit(3)
        else:
            send({"jsonrpc": "2.0", "id": mid, "error": {"code": -32602,
                  "message": "Tool " + name + " not found"}})
            continue
        send({"jsonrpc": "2.0", "id": mid, "result": result})
    else:
        send({"jsonrpc": "2.0", "id": mid, "error": {"code": -32601, "message": "no " + method}})
