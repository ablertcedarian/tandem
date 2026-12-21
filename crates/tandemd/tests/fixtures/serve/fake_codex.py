#!/usr/bin/env python3
"""Fake `codex` CLI for the `tandemd serve` end-to-end test (tests/serve_drivers.rs).

`codex app-server` answers from a recorded session (`fixtures/codex/ok-turn.ndjson`): each
request gets the recorded result for its method, and `turn/start` replays the recorded turn's
notifications with fresh turn and item ids. Every launch and every request is appended to
`calls.jsonl` next to this script with the `CODEX_HOME` it ran under, so the test can see
which login served what.
"""

import itertools
import json
import os
import sys

HERE = os.path.dirname(os.path.abspath(__file__))
CONF = json.load(open(os.path.join(HERE, "fake.json")))
HOME = os.environ.get("CODEX_HOME")


def log(entry):
    entry.update({"cli": "codex", "pid": os.getpid(), "ppid": os.getppid(), "codex_home": HOME})
    with open(os.path.join(HERE, "calls.jsonl"), "a") as f:
        f.write(json.dumps(entry) + "\n")


def out(frame):
    sys.stdout.write(json.dumps(frame) + "\n")
    sys.stdout.flush()


def recording():
    results, turn, pending, in_turn = {}, [], {}, False
    for line in open(CONF["codex_fixture"]):
        d = json.loads(line)
        f = d.get("frame", {})
        if d["type"] == "expect_outbound" and "method" in f and "id" in f:
            pending[f["id"]] = f["method"]
            in_turn = in_turn or f["method"] == "turn/start"
        elif d["type"] == "emit_inbound":
            if "id" in f and "result" in f and f["id"] in pending:
                results.setdefault(pending.pop(f["id"]), f["result"])
            elif "method" in f and "id" not in f and in_turn:
                turn.append(f)
                if f["method"] == "turn/completed":
                    in_turn = False
    return results, turn


def main():
    if "--version" in sys.argv:
        print("codex-cli 0.173.0")
        return
    if sys.argv[1:2] != ["app-server"]:
        print("fake codex: unsupported: %s" % sys.argv[1:], file=sys.stderr)
        sys.exit(2)
    log({"argv": sys.argv[1:]})
    try:
        import sandbox_probe  # only next to the fakes in tests/sandbox_serve.rs
        sandbox_probe.run(CONF, log, "codex")
    except ImportError:
        pass
    results, turn_frames = recording()
    rec_thread = results["thread/start"]["thread"]["id"]
    rec_turn = results["turn/start"]["turn"]["id"]
    item_ids = {f["params"]["item"]["id"] for f in turn_frames
                if f["method"] == "item/started"}
    counter = itertools.count(1)
    thread = rec_thread
    running = {}  # turn id -> thread id, for turns still in progress

    def swap(value, extra):
        text = json.dumps(value)
        for old, new in [(rec_thread, thread)] + extra:
            text = text.replace(old, new)
        return json.loads(text)

    for line in sys.stdin:
        line = line.strip()
        if not line:
            continue
        v = json.loads(line)
        method = v.get("method")
        if method is None or "id" not in v:
            continue
        log({"method": method, "params": v.get("params")})
        if method == "initialize":
            result = dict(results["initialize"], codexHome=HOME)
        elif method == "account/read":
            result = {"account": {"type": "chatgpt", "email": "%s@example.com"
                                  % os.path.basename(HOME or "default"), "planType": "plus"},
                      "requiresOpenaiAuth": True}
        elif method in ("thread/start", "thread/resume"):
            if method == "thread/resume":
                thread = v["params"]["threadId"]
            result = swap(results["thread/start"], [])
        elif method == "turn/start":
            n = next(counter)
            extra = [(rec_turn, "%s-%d" % (rec_turn, n))] + [
                (i, "%s-%d" % (i, n)) for i in item_ids]
            out({"id": v["id"], "result": swap(results["turn/start"], extra)})
            text = " ".join(i.get("text", "") for i in v["params"].get("input", []))
            if "slow" in text:
                # Starts and then runs until interrupted (the model never answers).
                turn_id = "%s-%d" % (rec_turn, n)
                running[turn_id] = v["params"]["threadId"]
                out({"method": "turn/started", "params": {"threadId": v["params"]["threadId"],
                     "turn": {"id": turn_id, "items": [], "status": "inProgress"}}})
                continue
            for f in turn_frames:
                out(swap(f, extra))
            continue
        elif method == "thread/loaded/list":
            result = {"data": sorted(set(running.values()) | {thread}), "nextCursor": None}
        elif method == "thread/turns/list":
            tid = v["params"]["threadId"]
            result = {"data": [{"id": t, "items": [], "status": "inProgress"}
                               for t, th in running.items() if th == tid], "nextCursor": None}
        elif method == "turn/interrupt":
            t = v["params"]["turnId"]
            if running.pop(t, None) is not None:
                out({"id": v["id"], "result": {}})
                out({"method": "turn/completed", "params": {"threadId": v["params"]["threadId"],
                     "turn": {"id": t, "items": [], "status": "interrupted"}}})
                continue
            result = {}
        else:
            result = results.get(method, {})
        out({"id": v["id"], "result": result})


if __name__ == "__main__":
    main()
