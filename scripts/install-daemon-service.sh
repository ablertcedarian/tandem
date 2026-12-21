#!/bin/sh
# Optional: runs tandemd on a Linux host as a systemd --user service, so it is up after a
# reboot without waiting for the desktop app (or a phone) to attach.
#
#   sh scripts/install-daemon-service.sh [--version V] [--uninstall] HOST
#
# Writes ~/.config/systemd/user/tandemd.service on HOST running
#   ~/.tandem/bin/<V>/tandemd --home ~/.tandem serve
# (exactly what `tandemd attach` starts when the app connects; V defaults to this checkout's
# version, and that binary must already be there: connect once with the app or run
# scripts/deploy-daemon.sh). It enables the unit, starts it (stopping a daemon that an attach
# started, so the unit owns it), and turns on lingering so the user manager, and the daemon,
# start at boot rather than at your first login. `loginctl enable-linger` may need root on
# hosts whose polkit does not let users set it for themselves: the script then prints the
# `sudo` command to run on the host.
#
# How it coexists with the desktop app: the app never starts or stops the daemon itself; it runs
# `tandemd attach --stdio`, which connects to the running daemon's socket and starts one only
# when nobody is listening. A daemon started that way while the unit is down holds the instance
# lock, so the unit's restarts fail (and give up after 5 tries in a minute) until that daemon
# exits; scripts/deploy-daemon.sh handles this. After a version bump (the app installs
# ~/.tandem/bin/<new>/tandemd), rerun this script with the new version so a reboot does not
# bring back the old daemon.
#
# Environment: the daemon finds harness CLIs through your login shell's PATH by itself
# (crates/tandemd/src/user_path.rs). Other variables a shell-started daemon would have inherited
# (API keys, proxies) go in ~/.tandem/daemon.env as KEY=value lines.
set -eu
version=""
uninstall=0
while [ $# -gt 1 ]; do
  case $1 in
    --version) version=$2; shift ;;
    --uninstall) uninstall=1 ;;
    *) echo "unknown option $1" >&2; exit 2 ;;
  esac
  shift
done
host=${1:?usage: install-daemon-service.sh [--version V] [--uninstall] HOST}
root=$(cd "$(dirname "$0")/.." && pwd)
[ -n "$version" ] || version=$(sed -n 's/^version = "\(.*\)"/\1/p' "$root/Cargo.toml" | head -n 1)

ssh "$host" sh -s "$version" "$uninstall" <<'EOF'
set -eu
version=$1
uninstall=$2
: "${XDG_RUNTIME_DIR:=/run/user/$(id -u)}"
export XDG_RUNTIME_DIR
command -v systemctl >/dev/null 2>&1 || { echo "error: no systemctl on $(hostname)" >&2; exit 1; }
systemctl --user show-environment >/dev/null 2>&1 || {
  echo "error: no systemd user manager reachable (XDG_RUNTIME_DIR=$XDG_RUNTIME_DIR)" >&2; exit 1; }
unit_dir=${XDG_CONFIG_HOME:-$HOME/.config}/systemd/user
unit=$unit_dir/tandemd.service
if [ "$uninstall" = 1 ]; then
  # Leaves the daemon running: stopping the unit would stop it, so only disable and remove.
  systemctl --user disable tandemd.service 2>/dev/null || true
  rm -f "$unit"
  systemctl --user daemon-reload
  echo "removed $unit (the running daemon, if any, keeps running; lingering left as it was)"
  exit 0
fi
bin=$HOME/.tandem/bin/$version/tandemd
[ -x "$bin" ] || { echo "error: $bin is missing; connect with the app or run scripts/deploy-daemon.sh first" >&2; exit 1; }
mkdir -p "$unit_dir" "$HOME/.tandem/logs"
cat >"$unit.tmp" <<UNIT
# Written by tandem's scripts/install-daemon-service.sh; rerun it after a version bump.
[Unit]
Description=tandem daemon
After=network-online.target
StartLimitIntervalSec=60
StartLimitBurst=5

[Service]
Type=simple
ExecStart=$bin --home $HOME/.tandem serve
EnvironmentFile=-$HOME/.tandem/daemon.env
# Agents run under per-run shims that outlive daemon restarts; stopping the unit must stop only
# the daemon itself, never what it spawned.
KillMode=process
Restart=on-failure
RestartSec=5
StandardOutput=null
StandardError=append:$HOME/.tandem/logs/daemon.log

[Install]
WantedBy=default.target
UNIT
mv "$unit.tmp" "$unit"
systemctl --user daemon-reload
systemctl --user enable tandemd.service >/dev/null
echo "wrote $unit"
echo "  ExecStart=$bin --home $HOME/.tandem serve"

# Hand the daemon over to the unit: stop one an attach (or deploy-daemon.sh) started.
if ! systemctl --user is-active --quiet tandemd.service; then
  for p in $(pgrep -f "^$HOME/.tandem/bin/[^/]*/tandemd --home .* serve\$" || true); do
    echo "stopping daemon pid $p (started outside systemd)"
    kill -TERM "$p" 2>/dev/null || true
    i=0
    while kill -0 "$p" 2>/dev/null; do
      i=$((i + 1)); [ $i -gt 100 ] && { kill -KILL "$p" 2>/dev/null || true; break; }
      sleep 0.1
    done
  done
  systemctl --user reset-failed tandemd.service 2>/dev/null || true
fi
systemctl --user restart tandemd.service
sleep 2
if systemctl --user is-active --quiet tandemd.service; then
  echo "tandemd.service is active (pid $(systemctl --user show -p MainPID --value tandemd.service))"
else
  echo "error: tandemd.service did not start; see journalctl --user -u tandemd and ~/.tandem/logs/daemon.log" >&2
  exit 1
fi

if [ "$(loginctl show-user "$(id -un)" -p Linger --value 2>/dev/null || echo no)" = yes ]; then
  echo "lingering is on: the daemon starts at boot"
elif loginctl enable-linger "$(id -un)" 2>/dev/null; then
  echo "turned lingering on: the daemon starts at boot"
else
  echo "lingering is off and could not be turned on without root; on $(hostname) run:"
  echo "  sudo loginctl enable-linger $(id -un)"
  echo "(until then the daemon starts with your first login session, not at boot)"
fi
EOF
