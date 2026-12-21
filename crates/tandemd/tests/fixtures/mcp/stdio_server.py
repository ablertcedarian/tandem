#!/usr/bin/env python3
"""A minimal stdio MCP server for the gateway tests (newline-delimited JSON-RPC).

Tools: `echo` (read-only) returns its arguments and the value of $GREETING; `write` records a
call; `slow` sleeps; `crash` exits the process. Server-to-client: after `initialize` it sends a
`ping` request to the client and checks that the client answers it. An optional first argument
names a file each `tools/call` tool name is appended to (to count deliveries); while the file
named by an optional second argument exists, the server hangs at startup (a slow upstream).
"""
import json
import os
import sys
import time

TOOLS = [
    {"name": "echo", "description": "Echo the arguments.",
     "inputSchema": {"type": "object"}, "annotations": {"readOnlyHint": True}},
    {"name": "write", "description": "Pretend to write.", "inputSchema": {"type": "object"}},
    {"name": "slow", "description": "Sleep a while.", "inputSchema": {"type": "object"}},
    {"name": "crash", "description": "Exit.", "inputSchema": {"type": "object"}},
]
pinged = {"answered": False}
CALL_LOG = sys.argv[1] if len(sys.argv) > 1 else None
HANG = sys.argv[2] if len(sys.argv) > 2 else None
while HANG and os.path.exists(HANG):
    time.sleep(0.1)


def send(msg):
    sys.stdout.write(json.dumps(msg) + "\n")
    sys.stdout.flush()


for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    msg = json.loads(line)
    mid = msg.get("id")
    method = msg.get("method")
    if method is None:
        if mid == "srv-ping" and "result" in msg:
            pinged["answered"] = True
        continue
    if method == "initialize":
        send({"jsonrpc": "2.0", "id": mid, "result": {
            "protocolVersion": msg["params"]["protocolVersion"],
            "capabilities": {"tools": {"listChanged": True}, "resources": {}},
            "serverInfo": {"name": "fixture", "version": "1"},
            "instructions": "fixture instructions"}})
    elif method == "notifications/initialized":
        send({"jsonrpc": "2.0", "id": "srv-ping", "method": "ping"})
    elif method == "tools/list":
        send({"jsonrpc": "2.0", "id": mid, "result": {"tools": TOOLS}})
    elif method == "resources/list":
        send({"jsonrpc": "2.0", "id": mid, "result": {"resources": [
            {"uri": "fixture://a", "name": "a"}]}})
    elif method == "tools/call":
        name = msg["params"]["name"]
        args = msg["params"].get("arguments", {})
        if CALL_LOG:
            with open(CALL_LOG, "a") as f:
                f.write(name + "\n")
        if name == "crash":
            sys.exit(3)
        if name == "slow":
            time.sleep(float(args.get("secs", 2)))
        text = json.dumps({"tool": name, "args": args, "greeting": os.environ.get("GREETING"),
                           "pinged": pinged["answered"], "pid": os.getpid()})
        send({"jsonrpc": "2.0", "id": mid, "result": {"content": [{"type": "text", "text": text}]}})
    elif mid is not None:
        send({"jsonrpc": "2.0", "id": mid, "error": {"code": -32601, "message": "nope"}})
