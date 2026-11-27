#!/usr/bin/env python3
"""Throughput / CPU / latency-under-load harness (run as root after `lab/lab.sh up`).

For each mode and link profile it runs iperf3 through the tunnel
(LAN -> internet = upstream, -R = downstream), samples CPU time of the
daemons and the impairment emulators from /proc, and pings during the
transfer to measure latency under load.

  lab/throughput.py [--modes ...] [--profiles realistic,fast] [--secs 10]
                    [--streams 4] [--out file.json]

Profiles:
  realistic  link rates as configured in lab.sh (down 600/150/50, up 40/20/10 Mbit/s)
  fast       no impairment at all: measures the daemon's own capacity
  mixed      cable + starlink + a 500 kbit/s third link (standby role):
             the slow link must not stall the aggregate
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
HZ = os.sysconf("SC_CLK_TCK")


def sh(*a, check=True, env=None):
    return subprocess.run(list(a), check=check, capture_output=True, text=True, env=env)


def cpu_ticks(pattern):
    """Sum utime+stime of processes whose cmdline matches pattern."""
    tot = {}
    for pid in os.listdir("/proc"):
        if not pid.isdigit():
            continue
        try:
            cmd = open(f"/proc/{pid}/cmdline", "rb").read().replace(b"\0", b" ").decode()
            if not re.search(pattern, cmd):
                continue
            f = open(f"/proc/{pid}/stat").read().rsplit(")", 1)[1].split()
            tot[pid] = int(f[11]) + int(f[12])
        except OSError:
            continue
    return sum(tot.values())


GROUPS = {"client": r"cygnusd client", "server": r"cygnusd server", "netemu": r"netemu bridge"}


def iperf(reverse, secs, streams, udp_rate=None):
    a = ["ip", "netns", "exec", "cy-lan", "iperf3", "-c", "198.18.0.2", "-t", str(secs), "-J",
         "-P", str(streams), "-O", "1"]
    if reverse:
        a.append("-R")
    if udp_rate:
        a += ["-u", "-b", udp_rate, "-l", "1300"]
    before = {g: cpu_ticks(p) for g, p in GROUPS.items()}
    t0 = time.time()
    ping = subprocess.Popen(["ip", "netns", "exec", "cy-lan", "ping", "-n", "-i", "0.1", "-w", str(secs),
                             "198.18.0.2"], stdout=subprocess.PIPE, text=True)
    r = subprocess.run(a, capture_output=True, text=True)
    pout, _ = ping.communicate()
    dt = time.time() - t0
    after = {g: cpu_ticks(p) for g, p in GROUPS.items()}
    try:
        j = json.loads(r.stdout)
        end = j["end"]
        if udp_rate:
            bps = end["sum"]["bits_per_second"]
            lost = end["sum"].get("lost_percent")
            retr = None
        else:
            bps = end["sum_received"]["bits_per_second"]
            retr = end["sum_sent"].get("retransmits")
            lost = None
    except Exception as e:  # noqa
        return {"error": f"iperf failed: {e}: {r.stderr[-300:]}"}
    rtts = sorted(float(x) for x in re.findall(r"time=([\d.]+)", pout))
    pct = lambda p: round(rtts[min(len(rtts) - 1, int(len(rtts) * p))], 1) if rtts else None  # noqa
    return {
        "mbps": round(bps / 1e6, 1), "retransmits": retr, "udp_lost_pct": lost,
        "cpu_pct": {g: round(100.0 * (after[g] - before[g]) / HZ / dt, 1) for g in GROUPS},
        "loaded_rtt_p50": pct(0.5), "loaded_rtt_p99": pct(0.99),
    }


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--modes", default="duplicate,bond_failover,bond_fec")
    ap.add_argument("--profiles", default="realistic,fast,mixed")
    ap.add_argument("--secs", type=int, default=10)
    ap.add_argument("--streams", type=int, default=4)
    ap.add_argument("--out", default=os.path.join(RUN, "throughput-results.json"))
    a = ap.parse_args()
    if os.geteuid() != 0:
        sys.exit("run as root")
    sh("pkill", "-f", "iperf3 -s", check=False)
    subprocess.Popen(["ip", "netns", "exec", "cy-inet", "iperf3", "-s", "-D"])
    time.sleep(0.5)
    res = []
    for prof in a.profiles.split(","):
        for mode in a.modes.split(","):
            env = dict(os.environ)
            if prof == "fast":
                sh(LABSH, "profile", "fast")
                env["LAB_RATES"] = "none"
            elif prof == "mixed":
                sh(LABSH, "profile", "realistic")
                # third link: 500 kbit/s both ways, standby role
                sh(LABSH, "impair", "2", "rate=500")
                env["LAB_STANDBY"] = "2"
                env["LAB_RATES"] = "mixed"
            else:
                sh(LABSH, "profile", "realistic")
            sh(LABSH, "start", mode, env=env)
            time.sleep(1.5)
            for direction, rev in (("up", False), ("down", True)):
                r = iperf(rev, a.secs, a.streams)
                r.update(mode=mode, profile=prof, direction=direction)
                res.append(r)
                print(json.dumps(r), flush=True)
    sh(LABSH, "stop", check=False)
    sh(LABSH, "profile", "realistic", check=False)
    sh("pkill", "-f", "iperf3 -s", check=False)
    with open(a.out, "w") as f:
        json.dump({"backend": open(os.path.join(RUN, "backend")).read().strip(),
                   "nproc": os.cpu_count(), "results": res}, f, indent=1)
    print("wrote", a.out)


if __name__ == "__main__":
    main()
