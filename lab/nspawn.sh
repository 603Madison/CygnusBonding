#!/bin/bash
# Boot a Debian/Ubuntu rootfs with systemd as PID 1 (systemd-nspawn), for
# testing units, the sandbox, watchdog, alerts and the Cockpit UI.
#   lab/nspawn.sh boot <name> <rootfs> [netns]   boot; inside netns <netns> if given
#   lab/nspawn.sh exec <name> <cmd...>           run a command in the container
#   lab/nspawn.sh stop <name>
# Works on hosts where PID 1 is not systemd (e.g. the Claude Code sandbox):
# uses --register=no and enters the container with nsenter.
set -euo pipefail
leader() { local p; p=$(pgrep -f "systemd-nspawn .*-M $1( |$)" | head -1) || return 1; pgrep -P "$p" | head -1; }
case ${1:-} in
  boot)
    name=$2 root=$3 ns=${4:-}
    mkdir -p /run/systemd/nspawn
    net=(--private-network)
    [[ -n $ns ]] && net=(--network-namespace-path="/run/netns/$ns")
    setsid systemd-nspawn -q -b -D "$root" -M "$name" --register=no --keep-unit "${net[@]}" \
        --bind=/dev/net/tun --capability=CAP_NET_ADMIN,CAP_NET_RAW --console=passive \
        > "/tmp/nspawn-$name.log" 2>&1 < /dev/null &
    for _ in $(seq 1 90); do
        if L=$(leader "$name") && [[ -n $L ]]; then
            s=$(nsenter -t "$L" -m -u -i -n -p systemctl is-system-running 2>/dev/null || true)
            [[ $s == running || $s == degraded ]] && { echo "$name: $s (leader $L)"; exit 0; }
        fi
        sleep 1
    done
    echo "$name did not boot; see /tmp/nspawn-$name.log" >&2; exit 1 ;;
  exec)
    name=$2; shift 2; L=$(leader "$name"); exec nsenter -t "$L" -m -u -i -n -p "$@" ;;
  stop)
    L=$(leader "$2") || exit 0
    nsenter -t "$L" -m -u -i -n -p systemctl poweroff 2>/dev/null || kill "$L"
    for _ in $(seq 1 30); do leader "$2" >/dev/null 2>&1 || exit 0; sleep 0.5; done ;;
  *) sed -n '2,8p' "$0"; exit 2 ;;
esac
