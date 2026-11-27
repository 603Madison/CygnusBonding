#!/usr/bin/env python3
"""Assert acceptance thresholds on a failover.py results file (used by CI)."""
import json, sys
j = json.load(open(sys.argv[1]))
fail = []
for r in j["results"]:
    name = f"{r['mode']}/{r['scenario']}/{r['interval_ms']}ms"
    if r["mode"] in ("duplicate", "bond_fec") and r["scenario"] in ("cut", "cut_slow") and r["lost_after_event"] > 0:
        fail.append(f"{name}: expected zero loss, lost {r['lost_after_event']}")
    if r["mode"] == "bond_failover" and r["scenario"] == "cut" and r["burst_ms"] > 1000:
        fail.append(f"{name}: outage {r['burst_ms']} ms > 1000 ms")
for f in fail:
    print("FAIL", f)
print(f"{len(j['results']) - len(fail)}/{len(j['results'])} checks ok")
sys.exit(1 if fail else 0)
