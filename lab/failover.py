#!/usr/bin/env python3
"""Failover measurement harness (run as root after `lab/lab.sh up`).

For each (mode, ping interval, scenario) it starts the tunnel, pings
198.18.0.2 from the LAN namespace through it at the given interval, applies
an impairment to a link at T=3 s and measures until T=9 s.

Reported per run:
  lost         ping replies missing in the whole run
  burst_ms     longest run of consecutive lost pings x interval
               (= user-visible outage for a hard cut)
  max_gap_ms   longest gap between consecutive replies minus the interval
  settle_ms    time from the event to the last lost ping within 2 s of it
  rtt_p50/p99  of the replies after the event
  detect_ms    from the event to the client log line marking the link down
               or degraded (BOND modes act on it; DUPLICATE doesn't need it)

Usage: lab/failover.py [--modes duplicate,bond_failover,bond_fec]
                       [--intervals 10,20,50] [--scenarios cut,loss30,lat300,cut_slow]
                       [--link 0] [--out results.json]
"""
import argparse
import json
import os
import re
import subprocess
import sys
import time

LAB = os.path.dirname(os.path.abspath(__file__))
LABSH = os.path.join(LAB, "lab.sh")
RUN = os.environ.get("LAB_RUN", "/tmp/cygnus-lab")

SCENARIOS = {
    # name: (link, impairment args applied at the event)
    "cut": (None, ["down"]),                       # hard outage, both directions
    "loss30": (None, ["loss=30"]),                 # heavy random loss
    "lat300": (None, ["delay=300"]),               # latency spike (+300 ms one way)
    "cut_slow": (2, ["down"]),                     # cut the slowest link (lte)
    "none": (None, ["show"]),                      # no event (baseline for --load runs)
}


def sh(*a, check=True, **kw):
    return subprocess.run(list(a), check=check, capture_output=True, text=True, **kw)


def ping_run(interval_ms, duration_s, event_at_s, event, load=None):
    count = int(duration_s * 1000 / interval_ms)
    lp = None
    if load:
        # background downstream UDP load through the tunnel during the event
        lp = subprocess.Popen(["ip", "netns", "exec", "cy-lan", "iperf3", "-c", "198.18.0.2", "-u", "-R",
                               "-b", load, "-l", "1300", "-t", str(int(duration_s) + 1), "-J"],
                              stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, text=True)
        time.sleep(0.5)
    p = subprocess.Popen(
        ["ip", "netns", "exec", "cy-lan", "ping", "-D", "-n", "-i", str(interval_ms / 1000.0),
         "-c", str(count), "-W", "1", "198.18.0.2"],
        stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True)
    t0 = time.time()
    time.sleep(event_at_s)
    t_event = time.time()
    event()
    out, _ = p.communicate()
    load_res = None
    if lp:
        lo, _ = lp.communicate()
        try:
            e = json.loads(lo)["end"]["sum"]
            load_res = {"load_mbps": round(e["bits_per_second"] / 1e6, 1), "load_lost_pct": round(e["lost_percent"], 3),
                        "load_lost_packets": e["lost_packets"]}
        except Exception:  # noqa
            load_res = {"load_error": True}
    replies = {}
    for line in out.splitlines():
        m = re.match(r"\[(\d+\.\d+)\].*icmp_seq=(\d+).*time=([\d.]+)", line)
        if m:
            replies[int(m.group(2))] = (float(m.group(1)), float(m.group(3)))
    return t0, t_event, count, replies, load_res


def analyse(t0, t_event, count, replies, interval_ms):
    seqs = range(1, count + 1)
    lost = [s for s in seqs if s not in replies]
    # longest run of consecutive lost seqs
    burst, run, prev = 0, 0, None
    for s in lost:
        run = run + 1 if prev is not None and s == prev + 1 else 1
        burst = max(burst, run)
        prev = s
    ts = sorted(v[0] for v in replies.values())
    gaps = [b - a for a, b in zip(ts, ts[1:])]
    max_gap = (max(gaps) * 1000 - interval_ms) if gaps else None
    # approximate send time of seq s: t0 + (s-1)*interval
    ev_seq = int((t_event - t0) * 1000 / interval_ms) + 1
    lost_after = [s for s in lost if s >= ev_seq - 2]
    # settle: last loss within 2 s of the event (later losses are background)
    win = [s for s in lost_after if (s - ev_seq) * interval_ms <= 2000]
    settle = ((win[-1] - ev_seq) * interval_ms) if win else 0
    rtts = sorted(v[1] for s, v in replies.items() if s >= ev_seq)

    def pct(p):
        return round(rtts[min(len(rtts) - 1, int(len(rtts) * p))], 1) if rtts else None

    return {
        "sent": count, "lost": len(lost), "lost_after_event": len(lost_after),
        "burst_ms": burst * interval_ms, "max_gap_ms": round(max_gap, 1) if max_gap is not None else None,
        "settle_ms": max(0, settle), "rtt_p50": pct(0.5), "rtt_p99": pct(0.99),
    }


def detect_ms(t_event, link):
    """First client log line after the event that changes the link's state."""
    try:
        lines = open(os.path.join(RUN, "client.log")).read().splitlines()
    except OSError:
        return None
    for l in lines:
        m = re.match(r"(\d+\.\d+) \S+ \[\w+\] link (\d+) \(\w+\) -> (\w+)", l)
        if m and int(m.group(2)) == link and float(m.group(1)) >= t_event and m.group(3) in ("down", "degraded"):
            return round((float(m.group(1)) - t_event) * 1000, 1)
    return None


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--modes", default="duplicate,bond_failover,bond_fec")
    ap.add_argument("--intervals", default="10,20,50")
    ap.add_argument("--scenarios", default="cut,loss30,lat300")
    ap.add_argument("--link", type=int, default=0, help="link to impair (0=cable, preferred)")
    ap.add_argument("--duration", type=float, default=9.0)
    ap.add_argument("--event-at", type=float, default=3.0)
    ap.add_argument("--load", default=None, help="background downstream UDP load, e.g. 150M")
    ap.add_argument("--out", default=os.path.join(RUN, "failover-results.json"))
    a = ap.parse_args()
    if os.geteuid() != 0:
        sys.exit("run as root")
    if a.load:
        sh("pkill", "-f", "iperf3 -s", check=False)
        subprocess.Popen(["ip", "netns", "exec", "cy-inet", "iperf3", "-s", "-D"])
        time.sleep(0.5)
    results = []
    for mode in a.modes.split(","):
        for sc in a.scenarios.split(","):
            link, args = SCENARIOS[sc]
            link = a.link if link is None else link
            for iv in [int(x) for x in a.intervals.split(",")]:
                sh(LABSH, "profile", "realistic")
                sh(LABSH, "start", mode)
                time.sleep(1.5)  # let probes settle link state / RTT estimates
                t0, tev, count, replies, lres = ping_run(
                    iv, a.duration, a.event_at,
                    lambda: sh(LABSH, "impair", str(link), *args), a.load)
                r = analyse(t0, tev, count, replies, iv)
                if lres:
                    r.update(lres, load=a.load)
                r.update(mode=mode, scenario=sc, link=link, interval_ms=iv,
                         detect_ms=detect_ms(tev, link))
                results.append(r)
                print(json.dumps(r), flush=True)
                sh(LABSH, "profile", "realistic")
    sh(LABSH, "stop", check=False)
    sh("pkill", "-f", "iperf3 -s", check=False)
    with open(a.out, "w") as f:
        json.dump({"backend": open(os.path.join(RUN, "backend")).read().strip(),
                   "probe_interval_ms": int(os.environ.get("LAB_PROBE_MS", 20)),
                   "dead_misses": int(os.environ.get("LAB_DEAD_MISSES", 4)),
                   "results": results}, f, indent=1)
    print("wrote", a.out)


if __name__ == "__main__":
    main()
