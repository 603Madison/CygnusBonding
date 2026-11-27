# Netns test lab

The lab is a router, three impaired WAN links, the aggregator, and a stand-in
for "the internet", all in network namespaces on one Linux host. Run
everything as root.

```
cy-lan 10.10.0.2 ── cy-rtr ─ wan0 ─ cy-emu0 ─ a0 ─┐
                    (cygnusd  wan1 ─ cy-emu1 ─ a1 ─┼─ cy-agg 203.0.113.1:51900 ── cy-inet 198.18.0.2
                     client)  wan2 ─ cy-emu2 ─ a2 ─┘  (cygnusd server, NAT)
```

## Setup

```sh
(cd daemon && cargo build --release) && (cd lab/netemu && cargo build --release)
apt-get install iproute2 iperf3 ethtool nftables
useradd -r -M -s /usr/sbin/nologin cygnus
lab/lab.sh up                       # namespaces, routing, NAT, MSS clamp, "realistic" profile
lab/lab.sh start bond_fec 2 1       # mode [k m]; both daemons run as user cygnus, 0 capabilities
ip netns exec cy-lan ping 198.18.0.2
lab/lab.sh impair 0 down            # hard-cut cable (both directions); "up" restores it
lab/lab.sh impair 1 dir=ba loss=5 delay=40 jitter=10 rate=100000
lab/lab.sh status                   # daemon status JSON + emulator counters
lab/lab.sh down
```

## Link profiles

`ab` is the router-to-aggregator (upstream) direction; `ba` is downstream.

| Profile | link0 "cable" | link1 "starlink" | link2 "lte" |
|---|---|---|---|
| `realistic` | 8 ms ±1, up 40 / down 600 Mbit/s | 22 ms ±5, 0.3% loss, up 20 / down 150 Mbit/s | 30 ms ±8, up 10 / down 50 Mbit/s |
| `clean` | 8 ms | 22 ms | 30 ms |
| `fast` | none | none | none |

## Impairment backend

`lab.sh` uses `tc netem` when the kernel has `sch_netem`. Otherwise it falls
back to `netemu`, the userspace L2 bridge in `lab/netemu`, which offers the
same knobs: delay, uniform jitter without reordering, loss, rate limit,
queue limit and hard down. Force a backend with `LAB_BACKEND=netem|netemu`.

## Harnesses

```sh
python3 lab/failover.py  [--modes ...] [--intervals 10,20,50] [--scenarios cut,loss30,lat300,cut_slow]
python3 lab/throughput.py [--modes ...] [--profiles realistic,fast,mixed]
python3 lab/check_results.py results.json      # CI thresholds
```

Environment knobs for `lab.sh start`:

| Variable | Default | Effect |
|---|---|---|
| `LAB_PROBE_MS` | 20 | probe interval |
| `LAB_DEAD_MISSES` | 4 | missed probes before DOWN |
| `LAB_FEC_FLUSH` | 2 | FEC group flush (ms) |
| `LAB_MAXQ` | 50 | max queue (ms) |
| `LAB_STANDBY=<link>` | none | give that link the standby role |
| `LAB_RATES=realistic\|mixed\|none` | realistic | link rates written to the configs |

## Failover metrics

| Metric | Meaning |
|---|---|
| `burst_ms` | longest run of consecutive lost pings × interval: the user-visible outage |
| `max_gap_ms` | longest gap between replies minus the interval. It includes the RTT step when traffic moves to a slower link. |
| `detect_ms` | event to the client's log line marking the link DOWN/DEGRADED |
| `settle_ms` | event to the last lost ping within 2 s |
