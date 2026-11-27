#!/bin/bash
# Restart recovery: restart the router daemon, then the aggregator daemon,
# while pinging at 50 ms; report the longest gaps. Run as root after `lab.sh up`.
set -u
LAB=$(cd "$(dirname "$0")" && pwd); ROOT=$(dirname "$LAB")
R=${LAB_RUN:-/tmp/cygnus-lab}; BIN=${CYGNUSD:-$ROOT/daemon/target/release/cygnusd}
MODE=${1:-bond_failover}
SP=(setpriv --reuid=cygnus --regid=cygnus --init-groups --inh-caps=-all --bounding-set=-all --no-new-privs)
"$LAB/lab.sh" profile realistic >/dev/null; "$LAB/lab.sh" start "$MODE" | tail -1
restart() { # role ns
    local p; p=$(pgrep -f "cygnusd $1 "); kill "$p"; while kill -0 "$p" 2>/dev/null; do sleep 0.02; done
    ip netns exec "$2" "${SP[@]}" "$BIN" "$1" -c "$R/$1.toml" >> "$R/$1.log" 2>&1 &
    echo "$1 restarted at $(date +%s.%N)"; }
ip netns exec cy-lan ping -D -i 0.05 -c 300 198.18.0.2 > "$R/rp.txt" & sleep 3
restart client cy-rtr; sleep 5; restart server cy-agg
wait %1 2>/dev/null
python3 - "$R/rp.txt" <<'PY'
import re, sys
seqs = {int(m.group(2)): float(m.group(1)) for l in open(sys.argv[1]) if (m := re.match(r"\[(\d+\.\d+)\].*icmp_seq=(\d+)", l))}
print(f"replies {len(seqs)} of 300")
ts = sorted(seqs.values())
for g, a in sorted(((b - a), a) for a, b in zip(ts, ts[1:]))[-2:]:
    print(f"gap {g*1000:.0f} ms (interval 50) starting {a:.3f}")
PY
grep -hE "restarted|handshake complete|handshake from" "$R/client.log" "$R/server.log" | cut -c1-110
"$LAB/lab.sh" stop
