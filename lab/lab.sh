#!/usr/bin/env bash
# Cygnus netns lab: router + 3 impaired WAN links + aggregator + "internet".
#
#   cy-lan (10.10.0.2) -- cy-rtr [cygnusd client, cyg0] --wan0/1/2--> cy-emuN --> cy-agg [cygnusd server, cygs0] -- cy-inet (198.18.0.2)
#
# Usage (as root):
#   lab/lab.sh up                    create namespaces, links, routing, NAT
#   lab/lab.sh start <mode> [k m]    generate keys/configs, start both daemons (unprivileged)
#   lab/lab.sh stop                  stop daemons
#   lab/lab.sh impair <link> <args>  e.g. impair 0 dir=ab delay=10 jitter=2 loss=1 rate=40000 | down | up
#   lab/lab.sh profile <name>        apply a link profile (realistic|user|clean|fast)
#   lab/lab.sh status                show daemon status JSON and emulator counters
#   lab/lab.sh down                  tear everything down
#
# Impairment backend: real `tc netem` if the kernel has sch_netem, otherwise
# the userspace bridge lab/netemu (same knobs). Override with LAB_BACKEND=netem|netemu.
set -euo pipefail

LAB_DIR=$(cd "$(dirname "$0")" && pwd)
ROOT=$(dirname "$LAB_DIR")
RUN=${LAB_RUN:-/tmp/cygnus-lab}
NETEMU=${NETEMU:-$LAB_DIR/netemu/target/release/netemu}
CYGNUSD=${CYGNUSD:-$ROOT/daemon/target/release/cygnusd}
DUSER=${LAB_USER:-cygnus}
NLINKS=3
NSES="cy-lan cy-rtr cy-agg cy-inet cy-emu0 cy-emu1 cy-emu2"
PORT=51900

x() { ip netns exec "$@"; }
die() { echo "lab: $*" >&2; exit 1; }

backend() {
    if [[ -n "${LAB_BACKEND:-}" ]]; then echo "$LAB_BACKEND"; return; fi
    if [[ -f $RUN/backend ]]; then cat "$RUN/backend"; return; fi
    ip netns add cy-probe 2>/dev/null || true
    x cy-probe ip link add p0 type dummy 2>/dev/null || true
    if x cy-probe tc qdisc add dev p0 root netem delay 1ms 2>/dev/null; then echo netem; else echo netemu; fi
    ip netns del cy-probe 2>/dev/null || true
}

veth() { # ns1 if1 ns2 if2
    ip link add "$2" netns "$1" type veth peer name "$4" netns "$3"
    x "$1" ip link set "$2" up
    x "$3" ip link set "$4" up
}

noofl() { x "$1" ethtool -K "$2" tx off tso off gso off gro off >/dev/null 2>&1 || true; }

cmd_up() {
    [[ $EUID -eq 0 ]] || die "run as root"
    cmd_down >/dev/null 2>&1 || true
    mkdir -p "$RUN"; chmod 755 "$RUN"
    # Debian/Ubuntu udev ships /dev/net/tun as 0666; access control is the
    # tun device's owner (TUNSETIFF on an existing device checks it).
    [[ $(stat -c %a /dev/net/tun) == 666 ]] || chmod 666 /dev/net/tun
    local be; be=$(backend); echo "$be" > "$RUN/backend"
    echo "impairment backend: $be"
    for n in $NSES; do ip netns add "$n"; x "$n" ip link set lo up; done
    for n in cy-rtr cy-agg; do
        x $n sysctl -qw net.ipv4.ip_forward=1 net.ipv4.conf.all.rp_filter=0 net.ipv4.conf.default.rp_filter=0
        x $n sysctl -qw net.core.rmem_max=16777216 net.core.wmem_max=16777216 2>/dev/null || true
    done
    # LAB_ROUTER=container: the router is a booted Debian container (lab/e2e.sh)
    # that configures cy-rtr itself; interfaces are named like the N150's ports.
    local RW=(wan0 wan1 wan2) RL=r-lan
    [[ ${LAB_ROUTER:-} == container ]] && RW=(enp1s0 enp2s0 enp3s0) && RL=enp4s0
    echo "${LAB_ROUTER:-netns}" > "$RUN/router-mode"
    # LAN
    veth cy-lan l0 cy-rtr $RL
    x cy-lan ip addr add 10.10.0.2/24 dev l0
    x cy-lan ip route add default via 10.10.0.1
    [[ ${LAB_ROUTER:-} != container ]] && x cy-rtr ip addr add 10.10.0.1/24 dev r-lan
    # WANs through emulators
    x cy-agg ip addr add 203.0.113.1/32 dev lo
    for i in $(seq 0 $((NLINKS-1))); do
        veth cy-rtr ${RW[$i]} cy-emu$i e${i}a
        veth cy-emu$i e${i}b cy-agg a$i
        for p in "cy-rtr ${RW[$i]}" "cy-emu$i e${i}a" "cy-emu$i e${i}b" "cy-agg a$i"; do noofl $p; done
        x cy-agg ip addr add 172.16.$i.1/24 dev a$i
        if [[ ${LAB_ROUTER:-} != container ]]; then
        x cy-rtr ip addr add 172.16.$i.2/24 dev wan$i
        # per-WAN routing table, selected by SO_BINDTODEVICE (oif) or source
        x cy-rtr ip route add default via 172.16.$i.1 dev wan$i table $((100+i))
        x cy-rtr ip rule add oif wan$i lookup $((100+i)) prio 100
        x cy-rtr ip rule add from 172.16.$i.2 lookup $((100+i)) prio 101
        fi
        if [[ $be == netem ]]; then
            x cy-emu$i ip link add br0 type bridge
            x cy-emu$i ip link set e${i}a master br0
            x cy-emu$i ip link set e${i}b master br0
            x cy-emu$i ip link set br0 up
        else
            x cy-emu$i "$NETEMU" bridge e${i}a e${i}b "$RUN/emu$i.sock" > "$RUN/emu$i.log" 2>&1 &
        fi
    done
    # router has no default route in main: LAN traffic is policy-routed into the tunnel
    # aggregator <-> internet
    veth cy-agg x0 cy-inet i0
    x cy-agg ip addr add 198.18.0.1/24 dev x0
    x cy-inet ip addr add 198.18.0.2/24 dev i0
    x cy-inet ip route add default via 198.18.0.1
    # aggregator egress NAT: all tunneled traffic leaves with the aggregator's address
    x cy-agg nft -f - <<'EOF'
table ip cygnus_nat {
  chain post { type nat hook postrouting priority srcnat; oifname "x0" ip saddr 10.10.0.0/16 masquerade; }
}
EOF
    if [[ ${LAB_ROUTER:-} == container ]]; then
        # the WAN "ISPs": DHCP on each WAN subnet (like cable/Starlink/cellular)
        start_dhcp
        # nspawn mounts /proc/sys read-only inside the container, so apply the
        # package's sysctl.d file (what a real boot does) from the host
        x cy-rtr sysctl -q -e -p "$ROOT/packaging/sysctl/61-cygnus-router.conf" 2>/dev/null || true
        sleep 0.3; cmd_profile "${LAB_PROFILE:-user}"
        echo "lab up for a router container (runtime dir $RUN)"; return
    fi
    # router: when a tunnel's carrier is off, skip its routes (fallback)
    x cy-rtr sysctl -qw net.ipv4.conf.all.ignore_routes_with_linkdown=1 net.ipv4.conf.default.ignore_routes_with_linkdown=1
    # simple fallback for manual lab mode: LAN traffic via wan0 when no tunnel
    x cy-rtr ip rule add from 10.10.0.0/24 lookup 100 prio 210
    x cy-rtr nft -f - <<'EOF'
table ip cygnus_wan_nat {
  chain post { type nat hook postrouting priority srcnat; oifname "wan*" masquerade; }
}
EOF
    # router: MSS clamping for traffic entering any tunnel
    x cy-rtr nft -f - <<'EOF'
table inet cygnus_mss {
  chain fw { type filter hook forward priority mangle; oifname "cyg*" tcp flags syn tcp option maxseg size set rt mtu; }
}
EOF
    sleep 0.3
    cmd_profile realistic
    echo "lab up (runtime dir $RUN)"
}

# WAN-side DHCP servers (the "ISPs") for container mode. Extra arguments
# are passed to dnsmasq, e.g. --dhcp-host=<mac>,172.16.0.222 to renumber.
start_dhcp() {
    [[ -f $RUN/dnsmasq.pid ]] && kill "$(cat "$RUN/dnsmasq.pid")" 2>/dev/null && sleep 0.3
    x cy-agg dnsmasq --conf-file=/dev/null --port=0 --bind-interfaces --interface=a0,a1,a2 \
        --dhcp-range=172.16.0.50,172.16.0.99,10m --dhcp-range=172.16.1.50,172.16.1.99,10m \
        --dhcp-range=172.16.2.50,172.16.2.99,10m --dhcp-leasefile="$RUN/dnsmasq.leases" \
        --pid-file="$RUN/dnsmasq.pid" --log-facility="$RUN/dnsmasq.log" --log-dhcp "$@"
}

cmd_down() {
    cmd_stop >/dev/null 2>&1 || true
    [[ -f $RUN/dnsmasq.pid ]] && kill "$(cat "$RUN/dnsmasq.pid")" 2>/dev/null; rm -f "$RUN/dnsmasq.pid" "$RUN/dnsmasq.leases"
    pkill -f "$NETEMU bridge" 2>/dev/null || true
    for n in $NSES; do ip netns del "$n" 2>/dev/null || true; done
    rm -f "$RUN"/emu*.sock "$RUN/backend" "$RUN"/netem-*
}

# ---- impairments -------------------------------------------------------
# netem backend keeps per-direction state in files and re-applies the qdisc
netem_apply() { # link dir
    local i=$1 d=$2 f="$RUN/netem-$1-$2" dev ns
    ns=cy-emu$i
    [[ $d == ab ]] && dev=e${i}b || dev=e${i}a
    # shellcheck disable=SC1090
    local delay=0 jitter=0 loss=0 rate=0 limit=200 down=0
    [[ -f $f ]] && . "$f"
    local a="delay ${delay}ms"
    [[ $jitter != 0 ]] && a+=" ${jitter}ms"
    if [[ $down == 1 ]]; then a+=" loss 100%"; elif [[ $loss != 0 ]]; then a+=" loss ${loss}%"; fi
    [[ $rate != 0 ]] && a+=" rate ${rate}kbit"
    a+=" limit 100000"
    x $ns tc qdisc replace dev $dev root netem $a
}

cmd_impair() {
    local i=$1; shift
    if [[ $(backend) == netemu ]]; then
        "$NETEMU" ctl "$RUN/emu$i.sock" "$@"
        return
    fi
    local dirs="ab ba" d
    for tok in "$@"; do [[ $tok == dir=* ]] && dirs=${tok#dir=} && [[ $dirs == both ]] && dirs="ab ba"; done
    for d in $dirs; do
        local f="$RUN/netem-$i-$d"; touch "$f"
        for tok in "$@"; do
            case $tok in
                dir=*|show) ;;
                down) echo "down=1" >> "$f" ;;
                up) echo "down=0" >> "$f" ;;
                reset) : > "$f" ;;
                *=*) echo "${tok%%=*}=${tok#*=}" >> "$f" ;;
            esac
        done
        netem_apply "$i" "$d"
    done
    for tok in "$@"; do [[ $tok == show ]] && x cy-emu$i tc -s qdisc show; done
    echo ok
}

cmd_profile() {
    case ${1:-realistic} in
        realistic)
            # ab = router->aggregator (upstream), ba = downstream
            cmd_impair 0 reset >/dev/null
            cmd_impair 0 dir=ab delay=8 jitter=1 rate=40000 >/dev/null     # cable up 40M
            cmd_impair 0 dir=ba delay=8 jitter=1 rate=600000 >/dev/null    # cable down 600M
            cmd_impair 1 reset >/dev/null
            cmd_impair 1 dir=ab delay=22 jitter=5 loss=0.3 rate=20000 >/dev/null   # starlink up 20M
            cmd_impair 1 dir=ba delay=22 jitter=5 loss=0.3 rate=150000 >/dev/null  # starlink down 150M
            cmd_impair 2 reset >/dev/null
            cmd_impair 2 dir=ab delay=30 jitter=8 rate=10000 >/dev/null    # lte up 10M
            cmd_impair 2 dir=ba delay=30 jitter=8 rate=50000 >/dev/null    # lte down 50M
            ;;
        user)
            # owner's test environment: fiber 500/500, starlink 100/10, cellular 300/20
            cmd_impair 0 reset >/dev/null
            cmd_impair 0 dir=ab delay=4 jitter=1 rate=500000 >/dev/null     # fiber up 500M
            cmd_impair 0 dir=ba delay=4 jitter=1 rate=500000 >/dev/null     # fiber down 500M
            cmd_impair 1 reset >/dev/null
            cmd_impair 1 dir=ab delay=22 jitter=6 loss=0.3 rate=10000 >/dev/null   # starlink up 10M
            cmd_impair 1 dir=ba delay=22 jitter=6 loss=0.3 rate=100000 >/dev/null  # starlink down 100M
            cmd_impair 2 reset >/dev/null
            cmd_impair 2 dir=ab delay=30 jitter=10 rate=20000 >/dev/null   # cellular up 20M
            cmd_impair 2 dir=ba delay=30 jitter=10 rate=300000 >/dev/null  # cellular down 300M
            ;;
        clean)
            for i in 0 1 2; do cmd_impair $i reset >/dev/null; done
            cmd_impair 0 delay=8 >/dev/null; cmd_impair 1 delay=22 >/dev/null; cmd_impair 2 delay=30 >/dev/null
            ;;
        fast)
            for i in 0 1 2; do cmd_impair $i reset >/dev/null; done ;;
        *) die "unknown profile $1" ;;
    esac
    echo "profile ${1:-realistic} applied"
}

# ---- daemons -------------------------------------------------------------
link_rates() { # profile -> "up down" per link for configs
    case ${LAB_RATES:-realistic} in
        realistic) echo "40000 600000|20000 150000|10000 50000" ;;
        mixed) echo "40000 600000|20000 150000|500 500" ;;
        user) echo "500000 500000|10000 100000|20000 300000" ;;
        *) echo "0 0|0 0|0 0" ;;
    esac
}

cmd_start() {
    local mode=${1:-duplicate} k=${2:-2} m=${3:-1}
    cmd_stop >/dev/null 2>&1 || true
    [[ -x $CYGNUSD ]] || die "build the daemon first: (cd daemon && cargo build --release)"
    mkdir -p "$RUN"
    "$CYGNUSD" genkey > "$RUN/client.key"
    "$CYGNUSD" genkey > "$RUN/server.key"
    "$CYGNUSD" genpsk > "$RUN/psk"
    local cpub spub; cpub=$("$CYGNUSD" pubkey < "$RUN/client.key"); spub=$("$CYGNUSD" pubkey < "$RUN/server.key")
    IFS='|' read -r -a rates <<< "$(link_rates)"
    local names=(cable starlink lte)
    [[ ${LAB_RATES:-realistic} == user ]] && names=(fiber starlink cellular)
    {
        echo "name = \"lab\""
        echo "mode = \"$mode\""
        echo "tun = \"cyg0\""
        echo "server = \"203.0.113.1:$PORT\""
        echo "private_key_file = \"$RUN/client.key\""
        echo "server_public_key = \"$spub\""
        echo "psk_file = \"$RUN/psk\""
        echo "status_file = \"$RUN/client.json\""
        echo "metrics_listen = \"127.0.0.1:9610\""
        echo "max_queue_ms = ${LAB_MAXQ:-50}"
        echo "[probe]"
        echo "interval_ms = ${LAB_PROBE_MS:-20}"
        echo "dead_misses = ${LAB_DEAD_MISSES:-4}"
        echo "[fec]"
        echo "k = $k"
        echo "m = $m"
        echo "flush_ms = ${LAB_FEC_FLUSH:-2}"
        for i in $(seq 0 $((NLINKS-1))); do
            read -r up dn <<< "${rates[$i]}"
            echo "[[link]]"
            echo "id = $i"
            echo "name = \"${names[$i]}\""
            echo "interface = \"wan$i\""
            echo "up_kbps = $up"
            echo "down_kbps = $dn"
            [[ ${LAB_STANDBY:-} == "$i" ]] && echo "role = \"standby\""
        done
    } > "$RUN/client.toml"
    cat > "$RUN/server.toml" <<EOF
name = "lab"
listen = "203.0.113.1:$PORT"
tun = "cygs0"
private_key_file = "$RUN/server.key"
client_public_keys = ["$cpub"]
psk_file = "$RUN/psk"
status_file = "$RUN/server.json"
metrics_listen = "127.0.0.1:9611"
max_queue_ms = ${LAB_MAXQ:-50}
EOF
    chown "$DUSER" "$RUN"/client.key "$RUN"/server.key "$RUN"/psk
    chmod 600 "$RUN"/client.key "$RUN"/server.key "$RUN"/psk
    chown "$DUSER" "$RUN"; rm -f "$RUN"/client.json "$RUN"/server.json
    # tun devices are created by root and handed to the daemon user, so the
    # daemon itself needs no capabilities at all
    x cy-rtr ip tuntap add dev cyg0 mode tun user "$DUSER" 2>/dev/null || true
    x cy-rtr sysctl -qw net.ipv4.conf.cyg0.ignore_routes_with_linkdown=1
    x cy-rtr ip addr replace 10.99.0.2/30 dev cyg0
    x cy-rtr ip link set cyg0 mtu 1380 up
    x cy-rtr ip route replace default dev cyg0 table 200
    x cy-rtr ip rule del prio 200 2>/dev/null || true
    x cy-rtr ip rule add from 10.10.0.0/24 lookup 200 prio 200
    x cy-agg ip tuntap add dev cygs0 mode tun user "$DUSER" 2>/dev/null || true
    x cy-agg ip addr replace 10.99.0.1/30 dev cygs0
    x cy-agg ip link set cygs0 mtu 1380 up
    x cy-agg ip route replace 10.10.0.0/24 dev cygs0
    local SP=(setpriv --reuid="$DUSER" --regid="$DUSER" --init-groups --inh-caps=-all --bounding-set=-all --no-new-privs)
    x cy-agg "${SP[@]}" "$CYGNUSD" server -c "$RUN/server.toml" > "$RUN/server.log" 2>&1 &
    echo $! > "$RUN/server.pid"
    x cy-rtr "${SP[@]}" "$CYGNUSD" client -c "$RUN/client.toml" > "$RUN/client.log" 2>&1 &
    echo $! > "$RUN/client.pid"
    # wait for the tunnel
    for _ in $(seq 1 50); do
        if x cy-lan ping -c1 -W0.2 198.18.0.2 >/dev/null 2>&1; then echo "tunnel up (mode $mode)"; return 0; fi
        sleep 0.1
    done
    echo "tunnel did not come up; logs:" >&2; tail -n5 "$RUN/client.log" "$RUN/server.log" >&2; return 1
}

cmd_stop() {
    for r in client server; do
        [[ -f $RUN/$r.pid ]] && kill "$(cat "$RUN/$r.pid")" 2>/dev/null || true
        rm -f "$RUN/$r.pid"
    done
    # match on our config path so stray instances (any binary path) die too
    pkill -f "cygnusd (client|server) -c $RUN/" 2>/dev/null || true
    for _ in $(seq 1 50); do pgrep -f "cygnusd (client|server) -c $RUN/" >/dev/null || break; sleep 0.05; done
    sleep 0.2
}

cmd_status() {
    for r in client server; do echo "== $r"; cat "$RUN/$r.json" 2>/dev/null; echo; done
    if [[ $(backend) == netemu ]]; then for i in 0 1 2; do "$NETEMU" ctl "$RUN/emu$i.sock" show; done; fi
}

case ${1:-} in
    up) cmd_up ;;
    down) cmd_down; echo "lab down" ;;
    start) shift; cmd_start "$@" ;;
    stop) cmd_stop ;;
    impair) shift; cmd_impair "$@" ;;
    profile) shift; cmd_profile "$@" ;;
    status) cmd_status ;;
    dhcp) shift; start_dhcp "$@" ;;
    *) sed -n '2,20p' "$0"; exit 2 ;;
esac
