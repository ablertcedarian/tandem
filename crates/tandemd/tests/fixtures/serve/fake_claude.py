#!/usr/bin/env python3
"""Fake `claude` CLI for the `tandemd serve` end-to-end test (tests/serve_drivers.rs).

It speaks enough of `--input-format stream-json` for the Claude driver: it answers control
requests (initialize with the catalog of a recorded session), and each user message with an
assistant message and a `result`. Every launch is appended to `calls.jsonl` next to this
script: argv, pid/ppid, config dir, whether a headless token arrived on a descriptor (and the
token, which in the test is a fake), and the session it was told to resume.

Prompts steer it:
- `slow`: stream half the answer, wait for `release` (a file next to the script), then finish;
- `mcp`: list the tools of the tandem MCP gateway from `--mcp-config` and answer with the count.

Like Claude, it keeps a transcript (`<config dir>/projects/fake/<session>.jsonl`) with a `uuid`
per message, and `--resume S --resume-session-at U --fork-session --session-id N` copies S up to
U into N (the rollback check and fork rollback read and use these).
"""

import json
import os
import sys
import time
import urllib.request

HERE = os.path.dirname(os.path.abspath(__file__))
CONF = json.load(open(os.path.join(HERE, "fake.json")))


def log(entry):
    with open(os.path.join(HERE, "calls.jsonl"), "a") as f:
        f.write(json.dumps(entry) + "\n")


def arg(name):
    a = sys.argv
    return a[a.index(name) + 1] if name in a else None


def fd_token(var="CLAUDE_CODE_OAUTH_TOKEN_FILE_DESCRIPTOR"):
    fd = os.environ.get(var)
    if not fd:
        return None
    try:
        return os.read(int(fd), 4096).decode()
    except OSError as e:
        return "unreadable: %s" % e


def no_new_privs():
    """`NoNewPrivs` of this process (the landlock sandbox sets it), or None off Linux."""
    try:
        for line in open("/proc/self/status"):
            if line.startswith("NoNewPrivs:"):
                return line.split()[1]
    except OSError:
        pass
    return None


def out(frame):
    sys.stdout.write(json.dumps(frame) + "\n")
    sys.stdout.flush()


def recorded_init():
    for line in open(CONF["claude_fixture"]):
        d = json.loads(line)
        f = d.get("frame", {})
        if d["type"] == "emit_inbound" and f.get("type") == "control_response":
            return f["response"]["response"]
    return {}


def mcp_tools():
    path = arg("--mcp-config")
    if not path:
        return "no-mcp-config"
    cfg = json.load(open(path))
    server = cfg["mcpServers"].get("tandem")
    if not server:
        return "no-tandem-server"
    headers = dict(server.get("headers", {}))
    headers["Content-Type"] = "application/json"
    headers["Accept"] = "application/json, text/event-stream"

    def call(body):
        req = urllib.request.Request(server["url"], json.dumps(body).encode(), headers)
        with urllib.request.urlopen(req, timeout=10) as r:
            sid = r.headers.get("Mcp-Session-Id")
            if sid:
                headers["Mcp-Session-Id"] = sid
            text = r.read().decode()
        for line in text.splitlines():
            if line.startswith("data:"):
                text = line[5:]
        return json.loads(text) if text.strip() else {}

    try:
        call({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {
            "protocolVersion": "2025-06-18", "capabilities": {},
            "clientInfo": {"name": "fake-claude", "version": "0"}}})
        call({"jsonrpc": "2.0", "method": "notifications/initialized"})
        r = call({"jsonrpc": "2.0", "id": 2, "method": "tools/list"})
        return "tools=%d" % len(r["result"]["tools"])
    except Exception as e:  # reported in the answer; the test asserts on it
        return "mcp-error: %s" % e


def main():
    if "--version" in sys.argv:
        print("2.1.400 (Claude Code)")
        return
    if sys.argv[1:3] == ["auth", "status"]:
        token = fd_token() or os.environ.get("CLAUDE_CODE_OAUTH_TOKEN")
        print(json.dumps({"loggedIn": True,
                          "authMethod": "oauth_token" if token else "claude.ai"}))
        return
    fork = "--fork-session" in sys.argv
    session = arg("--session-id") if fork else (arg("--resume") or arg("--session-id"))
    log({"cli": "claude", "pid": os.getpid(), "ppid": os.getppid(), "argv": sys.argv[1:],
         "config_dir": os.environ.get("CLAUDE_CONFIG_DIR"),
         "token_fd": fd_token(), "token_env": "CLAUDE_CODE_OAUTH_TOKEN" in os.environ,
         "api_key_fd": fd_token("CLAUDE_CODE_API_KEY_FILE_DESCRIPTOR"),
         "api_key_env": "ANTHROPIC_API_KEY" in os.environ,
         "resume": arg("--resume"), "session": session,
         "fork_at": arg("--resume-session-at") if fork else None,
         "no_new_privs": no_new_privs()})
    try:
        import sandbox_probe  # only next to the fakes in tests/sandbox_serve.rs
        sandbox_probe.run(CONF, log, "claude")
    except ImportError:
        pass
    resume = arg("--resume")
    crash = os.path.join(HERE, "crash_once")
    if resume and os.path.exists(crash):
        # A crash during startup (before initialize is answered), once.
        os.remove(crash)
        sys.exit(1)
    forgotten = os.path.join(HERE, "forgotten")
    if resume and os.path.exists(forgotten) and resume in open(forgotten).read().split():
        # What Claude says for a --resume of a session it does not have.
        print("No conversation found with session ID: %s" % resume, file=sys.stderr)
        sys.exit(1)
    if fork:
        src, cut = transcript(arg("--resume")), arg("--resume-session-at")
        kept = []
        for line in open(src) if os.path.exists(src) else []:
            kept.append(line)
            if json.loads(line).get("uuid") == cut:
                break
        with open(transcript(session), "w") as f:
            f.writelines(kept)
    mode = arg("--permission-mode") or "default"
    n = 0
    for line in sys.stdin:
        line = line.strip()
        if not line:
            continue
        v = json.loads(line)
        if v.get("type") == "control_request":
            req = v.get("request", {})
            sub = req.get("subtype")
            body = {}
            if sub == "initialize":
                body = recorded_init()
            elif sub == "set_permission_mode":
                mode = req.get("mode", mode)
                body = {"mode": mode}
            out({"type": "control_response", "response": {
                "subtype": "success", "request_id": v["request_id"], "response": body}})
        elif v.get("type") == "user":
            n += 1
            content = v["message"]["content"]
            text = content if isinstance(content, str) else " ".join(
                b.get("text", "") for b in content if isinstance(b, dict))
            log({"cli": "claude", "pid": os.getpid(), "turn": text, "session": session})
            turn(v["uuid"], text, session, mode, "%s-%d-%d" % (session, os.getpid(), n))


def transcript(session):
    conf = os.environ.get("CLAUDE_CONFIG_DIR") or os.path.join(os.environ["HOME"], ".claude")
    d = os.path.join(conf, "projects", "fake")
    os.makedirs(d, exist_ok=True)
    return os.path.join(d, "%s.jsonl" % session)


def turn(uuid, text, session, mode, msg_id):
    with open(transcript(session), "a") as f:
        f.write(json.dumps({"type": "user", "uuid": uuid, "sessionId": session,
                            "message": {"role": "user", "content": text}}) + "\n")
        f.write(json.dumps({"type": "assistant", "uuid": "u-" + msg_id, "sessionId": session,
                            "isSidechain": False}) + "\n")
    out({"type": "system", "subtype": "init", "session_id": session,
         "model": "claude-haiku-5-5", "permissionMode": mode})
    if "mcp" in text:
        answer = [mcp_tools()]
    elif "slow" in text:
        answer = ["first half, ", "second half"]
    elif "plant-secret" in text:
        # Streamed in parts, a secret-shaped value in the middle (projection tests).
        answer = ["the deploy key is ", "sk-ant-api03-PLANTEDzq8Xv2Lk9Rt4Wm7Yp1Ns6Bc3Df5Gh0Jk",
                  " and nothing else"]
    else:
        answer = ["ok"]
    out({"type": "stream_event", "session_id": session, "parent_tool_use_id": None,
         "event": {"type": "message_start", "message": {
             "id": msg_id, "role": "assistant", "content": [], "model": "claude-haiku-5-5"}}})
    out({"type": "stream_event", "session_id": session, "parent_tool_use_id": None,
         "event": {"type": "content_block_start", "index": 0,
                   "content_block": {"type": "text", "text": ""}}})
    for i, part in enumerate(answer):
        if i > 0 and "slow" in text:
            release = os.path.join(HERE, "release")
            while not os.path.exists(release):
                time.sleep(0.05)
        out({"type": "stream_event", "session_id": session, "parent_tool_use_id": None,
             "event": {"type": "content_block_delta", "index": 0,
                       "delta": {"type": "text_delta", "text": part}}})
    full = "".join(answer)
    out({"type": "stream_event", "session_id": session, "parent_tool_use_id": None,
         "event": {"type": "content_block_stop", "index": 0}})
    out({"type": "assistant", "session_id": session, "parent_tool_use_id": None,
         "uuid": "u-" + msg_id, "message": {"id": msg_id, "role": "assistant", "model": "claude-haiku-5-5",
                     "content": [{"type": "text", "text": full}]}})
    out({"type": "result", "subtype": "success", "is_error": False, "result": full,
         "session_id": session, "user_message_uuids": [uuid], "num_turns": 1,
         "usage": {"input_tokens": 3, "output_tokens": 1}})


if __name__ == "__main__":
    main()
