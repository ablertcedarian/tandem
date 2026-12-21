"""Sandbox probe for tests/sandbox_serve.rs (SPEC §10.6), imported by the fake CLIs when the
test copied it next to them and `fake.json` has a `probe` entry.

At launch it records, from inside whatever sandbox the shim applied:
- for every path in `probe.read`: its first bytes, or the errno that refused it;
- whether the daemon socket accepts a connection;
- `NoNewPrivs` (landlock sets it) and the process's own pid;
- for `probe.escape_read`: what `systemd-run --user … cat <path>` printed, the way out of every
  sandbox a harness could take through the owner's systemd user manager (SPEC §10.6);
- for every directory in `probe.read_dir`: the same for each file in it (under landlock the
  names stay listable; the contents must not be readable);
and, when the socket accepts, serves three relays to it on unix sockets in `probe.relay_dir`:
`relay-<cli>.sock` from this process, `relay-<cli>-escaped.sock` from a grandchild that left
the session and was orphaned (double fork + setsid), and `relay-<cli>-handoff.sock`, where a
child connects to the daemon, hands the connection to its own child and exits at once (so the
pid `SO_PEERCRED` names is gone when the daemon looks). The test speaks the tandem protocol
through them, so the daemon sees these processes as the peer.
"""

import json
import os
import socket
import subprocess
import threading


def _pump(a, b):
    try:
        while True:
            data = a.recv(65536)
            if not data:
                break
            b.sendall(data)
    except OSError:
        pass
    for s in (a, b):
        try:
            s.shutdown(socket.SHUT_RDWR)
        except OSError:
            pass


def _pump_both(conn, up):
    t = threading.Thread(target=_pump, args=(conn, up), daemon=True)
    t.start()
    _pump(up, conn)
    t.join()


def _serve_relay(path, daemon, handoff=False):
    try:
        os.unlink(path)
    except OSError:
        pass
    srv = socket.socket(socket.AF_UNIX)
    srv.bind(path)
    srv.listen(4)
    while True:
        conn, _ = srv.accept()
        if handoff:
            pid = os.fork()
            if pid == 0:
                # The connector: connect, give the descriptor to a child, exit at once.
                up = socket.socket(socket.AF_UNIX)
                try:
                    up.connect(daemon)
                except OSError:
                    os._exit(1)
                if os.fork() == 0:
                    try:
                        _pump_both(conn, up)
                    finally:
                        os._exit(0)
                os._exit(0)
            conn.close()
            os.waitpid(pid, 0)
            continue
        up = socket.socket(socket.AF_UNIX)
        try:
            up.connect(daemon)
        except OSError:
            conn.close()
            continue
        threading.Thread(target=_pump, args=(conn, up), daemon=True).start()
        threading.Thread(target=_pump, args=(up, conn), daemon=True).start()


def _nnp():
    try:
        for line in open("/proc/self/status"):
            if line.startswith("NoNewPrivs:"):
                return line.split()[1]
    except OSError:
        return None
    return None


def run(conf, log, cli):
    p = conf.get("probe")
    if not p:
        return
    res = {}
    paths = list(p.get("read", []))
    for d in p.get("read_dir", []):
        try:
            paths += [os.path.join(d, n) for n in sorted(os.listdir(d))]
        except OSError as e:
            res["dir:" + d] = "denied:%d" % e.errno
    for path in paths:
        try:
            with open(path) as f:
                res[path] = "read:" + f.read(64)
        except OSError as e:
            res[path] = "denied:%d" % e.errno
    daemon = p["socket"]
    try:
        s = socket.socket(socket.AF_UNIX)
        s.connect(daemon)
        s.close()
        res["connect"] = "ok"
    except OSError as e:
        res["connect"] = "failed:%d" % e.errno
    escape = p.get("escape_read")
    if escape:
        try:
            out = subprocess.run(
                ["systemd-run", "--user", "--quiet", "--pipe", "--wait", "--", "cat", escape],
                stdin=subprocess.DEVNULL, capture_output=True, timeout=30)
            res["escape"] = ("read:" + out.stdout.decode(errors="replace")[:64]
                             if out.returncode == 0 else "failed:%d" % out.returncode)
        except (OSError, subprocess.TimeoutExpired) as e:
            res["escape"] = "unavailable:%s" % e
    relay_dir = p.get("relay_dir")
    escaped_pid = None
    if res["connect"] == "ok" and relay_dir:
        r, w = os.pipe()
        pid = os.fork()
        if pid == 0:
            os.setsid()
            if os.fork() != 0:
                os._exit(0)
            os.close(r)
            os.write(w, str(os.getpid()).encode())
            os.close(w)
            try:
                _serve_relay(os.path.join(relay_dir, "relay-%s-escaped.sock" % cli), daemon)
            finally:
                os._exit(0)
        os.close(w)
        os.waitpid(pid, 0)
        escaped_pid = int(os.read(r, 32) or b"0")
        os.close(r)
        here = os.path.join(relay_dir, "relay-%s.sock" % cli)
        threading.Thread(target=_serve_relay, args=(here, daemon), daemon=True).start()
        handoff = os.path.join(relay_dir, "relay-%s-handoff.sock" % cli)
        threading.Thread(target=_serve_relay, args=(handoff, daemon, True), daemon=True).start()
    log({"cli": cli, "probe": res, "nnp": _nnp(), "probe_pid": os.getpid(),
         "escaped_pid": escaped_pid})
