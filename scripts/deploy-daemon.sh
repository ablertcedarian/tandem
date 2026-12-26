#!/bin/sh
# Builds the musl tandemd from this checkout and swaps it in on a Linux host over ssh, without
# waiting for running turns: agents run under the daemon's shim (tandemd is its own shim on
# Linux), so they keep going through the restart and the new daemon re-attaches to them.
#
#   sh scripts/deploy-daemon.sh [--when-idle] [--no-build] HOST
#
# --when-idle  restart only once no run is open (for hosts whose agents predate the shim,
#              which a restart would still interrupt); asks the new binary (`tandemd open-runs`)
# --no-build   upload target/dist/tandemd-<arch>-unknown-linux-musl as it is
#
# The host's architecture (`uname -m`: x86_64 or aarch64) picks the musl target. The previous
# binary is kept as tandemd.prev next to the new one. When the daemon runs under the systemd
# user unit from scripts/install-daemon-service.sh, the restart goes through systemctl.
set -eu
when_idle=0
build=1
while [ $# -gt 1 ]; do
  case $1 in
    --when-idle) when_idle=1 ;;
    --no-build) build=0 ;;
    *) echo "unknown option $1" >&2; exit 2 ;;
  esac
  shift
done
host=${1:?usage: deploy-daemon.sh [--when-idle] [--no-build] HOST}
root=$(cd "$(dirname "$0")/.." && pwd)
cd "$root"
version=$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -n 1)

dir=".tandem/bin/$version"
uname_sm=$(ssh "$host" "uname -s; uname -m; mkdir -p $dir")
os=$(echo "$uname_sm" | sed -n 1p)
arch=$(echo "$uname_sm" | sed -n 2p)
[ "$os" = Linux ] || { echo "error: $host runs $os; this script deploys Linux daemons" >&2; exit 1; }
case $arch in
  x86_64 | amd64) target=x86_64-unknown-linux-musl ;;
  aarch64 | arm64) target=aarch64-unknown-linux-musl ;;
  *) echo "error: no musl target for $host's architecture $arch" >&2; exit 1 ;;
esac
bin=target/dist/tandemd-$target
if [ "$build" = 1 ]; then
  [ "$(uname -s)" = Linux ] || export TANDEM_ZIGBUILD=1
  sh apps/desktop/scripts/build-tandemd-musl.sh "$target" >/dev/null
fi
[ -f "$bin" ] || { echo "error: $bin does not exist (drop --no-build)" >&2; exit 1; }
want=$(shasum -a 256 "$bin" 2>/dev/null || sha256sum "$bin")
want=$(echo "$want" | cut -c1-12)
echo "tandemd $want ($target)"

tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
gzip -c "$bin" >"$tmp/tandemd.gz"
for try in 1 2 3; do
  scp -q "$tmp/tandemd.gz" "$host:$dir/tandemd.new.gz" &&
    got=$(ssh "$host" "cd $dir && gunzip -c tandemd.new.gz > tandemd.new && rm -f tandemd.new.gz && chmod 700 tandemd.new && sha256sum < tandemd.new | cut -c1-12") &&
    [ "$got" = "$want" ] && break
  echo "upload $try did not arrive intact; retrying" >&2
  [ "$try" = 3 ] && exit 1
done

# Staged: a rename leaves the running daemon (and its shims) on the file they started from.
ssh "$host" "cd $dir && if [ ! -e tandemd ]; then mv tandemd.new tandemd; elif [ \"\$(sha256sum < tandemd | cut -c1-12)\" != $want ]; then cp -p tandemd tandemd.prev && mv tandemd.new tandemd; else rm -f tandemd.new; fi"

if [ "$when_idle" = 1 ]; then
  echo "waiting for running turns to finish"
  # The just-installed binary reads the store read-only; python3 + sqlite3 is the fallback for
  # a --no-build binary that predates `tandemd open-runs`.
  cat >"$tmp/open-runs.sh" <<'EOF'
dir=$HOME/$1
if n=$("$dir/tandemd" --home "$HOME/.tandem" open-runs 2>/dev/null); then
  echo "$n"
elif command -v python3 >/dev/null 2>&1; then
  python3 -c "
import sqlite3, os
p = os.path.expanduser('~/.tandem/state/tandem.db')
c = sqlite3.connect('file:' + p + '?mode=ro', uri=True)
print(c.execute('select count(*) from runs where ended_ms is null').fetchone()[0])
"
else
  echo "error: $dir/tandemd has no open-runs command and python3 is missing; deploy a binary built from this checkout" >&2
  exit 3
fi
EOF
  while :; do
    # The wait can take hours, so a dropped connection (ssh exits 255: this machine slept, the
    # network blinked) is tried again; anything else is an error on the host.
    rc=0
    n=$(ssh -o ConnectTimeout=20 -o ServerAliveInterval=15 "$host" sh -s "$dir" <"$tmp/open-runs.sh") || rc=$?
    if [ "$rc" = 255 ]; then
      echo "lost $host while waiting; trying again" >&2
      sleep 30
      continue
    fi
    [ "$rc" = 0 ] || { echo "error: could not count open runs on $host" >&2; exit 1; }
    case $n in '' | *[!0-9]*) echo "error: unexpected open-runs answer from $host: $n" >&2; exit 1 ;; esac
    [ "$n" = 0 ] && break
    sleep 30
  done
fi

ssh "$host" sh -s "$dir" "$want" <<'EOF'
set -eu
dir=$HOME/$1
want=$2
pat="^$dir/tandemd --home .* serve\$"
# A daemon of any installed version (a version bump moves the binary to a new directory).
any="^$HOME/.tandem/bin/[^/]*/tandemd --home .* serve\$"
# Stops a daemon and waits for it (TERM, then KILL after 10 s).
stop() {
  kill -TERM "$1" 2>/dev/null || return 0
  i=0
  while kill -0 "$1" 2>/dev/null; do
    i=$((i + 1)); [ $i -gt 100 ] && { kill -KILL "$1" 2>/dev/null || true; break; }
    sleep 0.1
  done
}
: "${XDG_RUNTIME_DIR:=/run/user/$(id -u)}"
export XDG_RUNTIME_DIR
unit=0
if command -v systemctl >/dev/null 2>&1 && systemctl --user is-enabled --quiet tandemd.service 2>/dev/null; then
  unit=1
fi
mkdir -p "$HOME/.tandem/logs"
if [ "$unit" = 1 ]; then
  # systemd owns the daemon: stop the unit (KillMode=process: shims and agents stay), stop any
  # daemon an attach started outside it meanwhile (it would hold the instance lock), start.
  systemctl --user stop tandemd.service
  for p in $(pgrep -f "$any" || true); do stop "$p"; done
  systemctl --user reset-failed tandemd.service 2>/dev/null || true
  systemctl --user start tandemd.service
else
  old=$(pgrep -f "$any" | head -n 1 || true)
  if [ -n "$old" ]; then
    # Restart with the same arguments it ran with, on the new binary (the version may differ).
    args=$(tr '\0' ' ' < /proc/$old/cmdline | cut -d' ' -f2-)
    cmd="$dir/tandemd $args"
    stop "$old"
  else
    cmd="$dir/tandemd --home $HOME/.tandem serve"
  fi
  setsid nohup $cmd >/dev/null 2>>"$HOME/.tandem/logs/daemon.log" </dev/null &
fi
sleep 3
new=$(pgrep -f "$pat" | head -n 1 || true)
if [ -z "$new" ]; then
  if [ "$unit" = 1 ]; then
    echo "the daemon did not start; see journalctl --user -u tandemd (does the unit's ExecStart point at $dir? rerun scripts/install-daemon-service.sh)" >&2
  else
    echo "the daemon did not start; see ~/.tandem/logs/daemon.log" >&2
  fi
  exit 1
fi
got=$(sha256sum < /proc/$new/exe | cut -c1-12)
[ "$got" = "$want" ] || { echo "running $got, not $want" >&2; exit 1; }
shims=$(find "$HOME/.tandem/run" -path '*/shims/*.sock' 2>/dev/null | wc -l | tr -d ' ')
how=""
[ "$unit" = 1 ] && how=" under systemd"
echo "running pid $new ($got)$how; agents under shims: $shims"
EOF
