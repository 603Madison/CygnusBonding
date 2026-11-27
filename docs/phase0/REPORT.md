# Phase 0 report: OS selection and feasibility spike

Date: 2026-11-27. Status: **complete, awaiting your review.** Nothing past
Phase 0 has been started.

All numbers below come from files in [`results/`](results/). The generated
tables are in [`results/SUMMARY.md`](results/SUMMARY.md). Items marked
**UNVERIFIED** were not demonstrated.

## 1. Decision: Debian 13 "trixie", built as an appliance

The router OS is Debian 13 with:

- systemd-networkd and nftables;
- Cockpit plus our own `cygnus` Cockpit page;
- unattended-upgrades enabled by our router package.

The full evaluation, with sources, is in
[`os-evaluation.md`](os-evaluation.md). Weighted by your priority order the
scores are Debian **68/75**, OPNsense 51, OpenWrt 35, VyOS 24. The deciding
facts:

- **Security updates (criterion 1).**
  - Only Debian applies OS *and* kernel security fixes fully unattended
    through a first-party mechanism. It runs daily and can reboot in a
    maintenance window.
  - trixie has security support until 2028-08-09 and LTS until 2030-06-30.
  - OPNsense automates minor updates only. Its *major* upgrades (twice a
    year) are manual, and only the latest major gets security fixes.
  - OpenWrt and VyOS have no unattended mechanism.
- **Update safety (criterion 2).** I demonstrated it on a real Debian 13.8
  rootfs with the real unattended-upgrades 2.12. All 12 checks pass:
  [`results/update-test.txt`](results/update-test.txt).
  - **A, the hazard:** a third-party package with a strict library
    dependency made unattended-upgrades **hold back a Debian security
    update** ("kept back"). The same mechanism would let a carelessly
    packaged daemon freeze your router's security updates.
  - **B, our package:** it is a static binary with no `Depends:`, and the
    same security update applies unattended.
  - **C, an incompatible OS update** (a "kernel" without tun support):
    - apt still exits 0, so the update completes;
    - an alert is raised *before* the reboot that would activate it;
    - the tunnel unit's pre-start check then fails, so the unit fails safe
      and its `OnFailure=` raises an alert;
    - later OS updates keep working while the package is broken.
- **Extension model (criterion 3): the honest weak point.** OPNsense's
  plugin framework is better. On Debian we build the router-management
  forms ourselves (WAN/LAN/VLAN, firewall basics, DHCP/DNS, backups) as a
  Cockpit page over a single config file. See "The integration gap" in the
  evaluation. **If you want a full point-and-click firewall GUI, OPNsense is
  the alternative.** The cost is a manual major upgrade every 6 months and
  a weaker data path (below).

## 2. What was built

- **`daemon/`: `cygnusd`, in Rust.** One binary for both ends, 2.3 MB static
  musl.
  - Noise IKpsk2 handshake (WireGuard's pattern) via `snow`, with mac1,
    strictly increasing timestamps, 120 s rekey, PSK option and a
    key-rotation list.
  - Per-WAN `SO_BINDTODEVICE` sockets.
  - Probing every 20 ms with an RTT/jitter/loss state machine, hysteresis
    and flap damping.
  - All three modes, the adaptive reorder buffer and Reed-Solomon FEC.
  - Virtual-queue pacing so slow links can't stall the aggregate.
  - Boot-ID peer-restart detection.
  - Prometheus `/metrics`, JSON `/status` and a status file.
  - systemd `sd_notify` READY and watchdog.
- **Why Rust over Go:** both are memory-safe and both could do this.
  - Rust has no GC pauses on a latency-sensitive path.
  - It gives byte-level control over packet buffers.
  - It produces a small static binary.
  - `snow`, `ring` and `reed-solomon-erasure` are established crates.
  - cargo-fuzz/libFuzzer is first-class.

  Go's advantage is wireguard-go's ready-made tun offload code; I'll port
  the technique if Phase 2 needs it.
- **`lab/`:** the network-namespace lab, harnesses and CI thresholds.
  - `lab.sh`: router + 3 WANs + aggregator + "internet".
  - `failover.py`, `throughput.py`, `restart_test.sh`, `check_results.py`.
  - **`netemu`, a userspace impairment bridge**, used because this sandbox
    kernel has *no* `sch_netem` (see caveats). The lab uses real `tc netem`
    automatically when the kernel has it.
- **`packaging/`:** builds the static `.deb` and holds:
  - systemd units with a full sandbox and zero capabilities;
  - the `compat-check` and `alert` scripts;
  - the dpkg hook;
  - the unattended-upgrades config.
- **`updatetest/`:** the Debian update-safety test above.
- **`.github/workflows/`:** CI. It is written but **not yet run**; it runs
  on GitHub when this branch is pushed.
  - Per push: build, clippy, tests and lab smoke.
  - Weekly: Debian trixie, forky and sid, with the update test; opens an
    issue on failure.
  - Daily: `cargo audit` and fuzzing.
- **`docs/`:** architecture, security (threat model and vulnerability
  response), aggregator (units, metrics, firewall and NAT), updates, and
  `CLAUDE.md` for handoff.

## 3. Lab results

### Lab setup and caveats

- **Topology:** three emulated links, cable (16 ms RTT), Starlink (44 ms)
  and LTE (60 ms).
- **Impairment backend:** `netemu`, *not* `tc netem`. The kernel here was
  built without netem, fq, cake or clsact.
- **CPU:** both daemons, three emulators and iperf3 share 4 vCPUs.

### Failover with probe interval 20 ms (default)

The event is on the cable link, the preferred one, at T=3 s.

| Mode | Hard cut | 30% loss | +300 ms latency | Cut of slowest link |
|---|---|---|---|---|
| DUPLICATE | **0 lost** at 10/20/50 ms pings | 0 lost | 0 lost | 0 lost |
| BOND_FEC | **0 lost** at 10/20/50 ms pings | 0 lost | 0 lost | 0 lost |
| BOND_FAILOVER | **50–60 ms outage** (1–5 pings); detect 84–96 ms | 40–100 ms of loss; detect 134–233 ms | 0–50 ms; in-flight packets see +300 ms (p99 325 ms) | 0 lost |

- **10 ms probes.** Detection drops to 52–63 ms and the BOND_FAILOVER cut
  outage to **30–40 ms** ([`results/failover-probe10.json`](results/failover-probe10.json)).
  The price is twice the probe overhead, about 220 kbit/s for 3 links.
- **What "max reply gap" means.** In the zero-loss modes the gap is 23–38 ms.
  That's the RTT step from cable to Starlink, not an outage.

### Failover under load

This is downstream UDP while cutting the cable, with a no-cut baseline for
comparison.

| Load | Mode | Load lost, no cut | Load lost, cable cut |
|---|---|---|---|
| 60 Mbit/s (fits the surviving links) | DUPLICATE | 0% | 0.07% |
| | **BOND_FEC** | 0.085% | **0.055%** (no extra loss from the cut) |
| | BOND_FAILOVER | 0% | 0.93% (≈ the 90 ms detection window) |
| 150 Mbit/s (exceeds what survives) | DUPLICATE | 0% | 6.4% |
| | BOND_FEC | 0.055% | 5.3% |
| | BOND_FAILOVER | 0.026% | **0.98%** |

### Throughput

iperf3 TCP, 4 streams, through the tunnel.

| Profile | DUPLICATE (up / down) | BOND_FAILOVER (up / down) | BOND_FEC (up / down) |
|---|---|---|---|
| realistic links (link sums: up 70, down 800 Mbit/s) | 35 / 520 | **56 / 628** | 35 / 496 |
| fast: no impairment, daemon capacity | 390 / 397 | **978 / 956** | 375 / 332 |
| mixed: 500 kbit/s third link (standby) | 35 / 515 | 51 / 607 | 35 / 519 |

- **CPU.** Each daemon uses about 0.8–1.0 core at ~1 Gbit/s. The data path
  is still one syscall per packet, single-threaded per direction.

### Restart recovery

| What restarted | Gap |
|---|---|
| Router daemon | 167 ms |
| Aggregator daemon | 680 ms (600 ms stale detection + handshake) |

Source: [`results/restart-recovery.txt`](results/restart-recovery.txt).

### Least privilege

Both daemons run as user `cygnus` with `CapEff=0000000000000000`, in the lab
and in the logs. Per-WAN `SO_BINDTODEVICE` works unprivileged.

### Robustness testing

- **Unit and malformed-input tests:** 31 tests, including 1M-iteration
  garbage, bit-flip, forgery and replay tests. All pass
  ([`results/unit-and-malformed-tests.txt`](results/unit-and-malformed-tests.txt)).
- **Fuzzing:** libFuzzer, 60 s per target, about 2M executions in total.
  - Final run: no crashes ([`results/fuzz-60s.txt`](results/fuzz-60s.txt)).
  - The first run found one bug, listed below.

## 4. Bugs found and fixed during the spike

Listed because they changed the numbers, and because each one would have
hurt in production.

1. **Slow links could never come up (my bug).** Probes were evicted from the
   loss window before replies slower than 20 ms could arrive. Starlink and
   LTE therefore stayed DOWN, and traffic only "failed over" via the
   all-links-down fallback.
   - **The first full matrix is invalid because of this.** I kept it as
     [`results/failover-v0-baseline.json`](results/failover-v0-baseline.json)
     for transparency.
   - Fixed, with a regression test.
2. **Flapping under heavy loss.** A recovering link went straight back to
   UP, then failed again.
   - Fixed with a probation period: DEGRADED for 2 s, doubled per repeated
     flap.
   - BOND_FAILOVER under 30% loss went from 44–179 lost pings to 2–6.
3. **Peer restart broke the tunnel, found via the fuzzer.** A restarted
   peer's sequence numbers start over. The receiver's dedup window then
   dropped them as duplicates: a 3.6 s outage after a router-daemon restart,
   and in general up to "forever".
   - Fixed with a boot ID in the encrypted handshake.
   - Sequence numbers are now bounded below 2^62 at parse time.
   - Faster stale-session detection (600 ms).
   - Regression tests added.
4. **The lab's own bugs.** Stray processes survived `stop`, and veth
   checksum offload broke the AF_PACKET bridge. Both fixed and documented in
   `CLAUDE.md`.

## 5. Which targets look achievable

| Target | Verdict |
|---|---|
| BOND_FAILOVER failover ≤ 1 s (tunable) | **Achieved by a wide margin:** 50–60 ms at the default 20 ms probes, 30–40 ms at 10 ms probes. |
| DUPLICATE zero-gap failover | **Achieved** for hard cut, 30% loss and latency spikes, while the surviving links can carry the traffic. |
| BOND_FEC repairs a single-link outage without waiting for detection | **Achieved where capacity allows:** zero loss in all ping tests, and the 60 Mbit/s cut adds no loss. **But see the fundamental limit below.** |
| ≥ 400 Mbit/s in BOND modes on modest hardware; stretch 1 Gbit/s | **BOND_FAILOVER: yes in the lab** (628 down on realistic links; ~960–980 raw). **BOND_FEC: 496 down realistic, but not *protected* at that rate** (below). Real hardware is still to be measured: **I need to know what you're running on.** |
| Mixed-speed links: a slow link must not stall the aggregate | **Achieved:** a 500 kbit/s third link costs 3–4% versus the realistic profile, and nothing stalls. |
| MTU/MSS, reordering, probing, scoring | Basic versions work: fixed tun MTU 1380 plus nftables MSS clamp, adaptive reorder buffer, 20 ms probes, DOWN/DEGRADED/UP with flap damping. Gaps to close are under "Not done yet" below. |
| Least privilege, fuzzing, vulnerability process | **Done:** 0 capabilities, systemd sandbox, 3 fuzz targets, documented process ([`SECURITY.md`](../SECURITY.md)). |
| Updates never blocked; fail safe and alert | **Demonstrated** at the apt/dpkg level. The systemd part is **UNVERIFIED** (section 6). |

### Not done yet

- **Per-link MTU.** PMTU discovery for links with a smaller MTU, such as
  some cellular networks, is Phase 2.
- **BOND reordering cost.** It generates many TCP retransmits (~10k per 10 s
  at 628 Mbit/s). Phase 2 tunes it with delivery-rate feedback instead of
  configured link rates.
- **Rate headroom.** Under overload the virtual queue under-estimates the
  link's real queue, which is why DUPLICATE showed 245 ms of RTT after the
  cut at 150 Mbit/s. That needs a rate headroom setting.

### The fundamental limit on BOND_FEC, and why I'd change the design

To survive the loss of *any* single link with zero gap, the data has to be
reconstructible from the other links. So the protected data rate can never
exceed (sum of all link rates) − (largest link rate).

| With your links | Downstream | Upstream |
|---|---|---|
| Ceiling for *any* zero-gap scheme, **assuming my guessed rates** (cable 600/40, Starlink 150/20, LTE 50/10) | 800 − 600 = **~200 Mbit/s** | 70 − 40 = **~30 Mbit/s** |
| Your spec as written (k=2, m=1, each share on a different link, spread evenly) | 3 × min-link × 2/3 = **~100 Mbit/s** | **~20 Mbit/s** |

The lab shows this:
- At 150 Mbit/s, BOND_FEC keeps working without a cut (0.06% loss) but loses
  5.3% when the cable dies.
- The 496 Mbit/s throughput figure is real but *unprotected*. Saturated
  links drop out of FEC groups, so protection degrades exactly when you're
  using the capacity.

**Proposal (Phase 3):**

1. **Weighted share placement.** Fast links carry more shares, subject to m
   ≥ the shares on any single link. That reaches the ~200/30 Mbit/s
   ceiling.
2. **Adaptive per-flow protection.** Apply FEC to small and latency-sensitive
   flows, where it's cheap. Let bulk traffic fall back to failover
   semantics, which costs one detection window (~60 ms) when a link dies.
   This is effectively a *hybrid* mode, and probably what you want for a
   "bulk" VLAN.

For the "work" VLAN, DUPLICATE has the same physics: its zero-gap capacity
is the second-largest link (~150 down / ~20 up). Real-time work traffic fits
comfortably.

**Watch cellular data usage.** DUPLICATE sends *every* work-VLAN byte over
cellular too. If that plan is metered, we should mark cellular as "standby"
for DUPLICATE, so it carries a copy only when it's needed.

## 6. Unverified, and the caveats you should weigh

- **No real `tc netem`.** The kernel here lacks it; I used `netemu`, a
  userspace bridge with FIFO jitter, uniform distribution, loss, rate and
  hard down. The harness uses netem automatically elsewhere, and CI's
  lab-smoke job will try `modprobe sch_netem` on GitHub runners. Treat the
  numbers as indicative until rerun on your hardware with netem.
- **No booted systemd.** The update test ran in a chroot. These are
  **UNVERIFIED**:
  - the systemd `OnFailure=` and watchdog paths;
  - the unit sandbox options;
  - an actual reboot into a new kernel.

  Phase 1 verifies them on a booted Debian VM: `systemd-analyze security`,
  a forced watchdog timeout, and an `OnFailure` alert.
- **Throughput.** It was measured on 4 shared vCPUs with userspace
  emulators taking 0.7–1.5 cores. It is not representative of your router
  hardware in either direction.
- **No real WAN behaviour.** There is no CGNAT, no NAT rebinding, and no
  Starlink handover pattern or cellular radio-state latency (RRC idle →
  connected adds 50–200 ms on first packets). Probing every 20 ms keeps the
  radio connected, at the cost of cellular data: about 50 pps × 90 B ×
  2 directions ≈ 23 GB/month at 20 ms. **That's significant on a metered
  plan.** The probe rate needs to be per-link configurable, and lower on
  cellular when it's standby.
- **OPNsense was evaluated from documentation only.** No VM was available
  here, and no KVM. Its behaviour with third-party packages on *minor*
  updates is unverified.
- **CI workflows are untested.** They run for the first time on push.
- **Things not implemented yet:**
  - the router management UI (Cockpit page);
  - config rendering;
  - per-instance failure policy (`block` or `direct`);
  - the signed apt repo;
  - cookie (mac2) DoS protection;
  - zero-overlap server key rotation;
  - PMTU discovery.

  These are Phase 1–4 items, as planned.

## 7. Questions for you (needed before or early in Phase 1)

1. **Router hardware.** Throughput depends on it: CPU model, cores, NICs.
   Something like an Intel N100/N305 mini-PC with 2.5GbE ports is
   comfortable for 1 Gbit/s userspace. An ARM board may not be.
2. **Upload rates and caps.** I need the real upload rate of each link, and
   any **data caps** on Starlink and cellular. Caps decide the probe rates
   and whether cellular is "standby" in DUPLICATE.
3. **Aggregator VM.** How many vCPUs, and what bandwidth does the colo
   uplink allow? It needs to sustain the same packet rate as the router.
4. **Per-instance failure policy.** When an instance's tunnel is down, should
   that VLAN be **blocked** (fail closed, never leaks to a bare WAN) or fall
   back to **direct** WAN egress? This can be chosen per instance.
5. **Alerts.** How do you want them delivered? Options: email (needs an SMTP
   relay you have), a webhook, or ntfy (self-hosted). Prometheus/Alertmanager
   on the aggregator side is also an option.
6. **Reboot window.** OK to auto-reboot for kernel updates at 04:30 local?
7. **Router GUI scope.** Is the planned Cockpit-based router UI enough? It
   covers WAN/LAN/VLAN, firewall basics, port forwards, DHCP/DNS, tunnels,
   backups, updates and alerts. Or do you need an OPNsense-class firewall
   GUI, which would change the OS decision?

## 8. Proposed Phase 1 (DUPLICATE end-to-end), pending your answers

- **Router package `cygnus-router`.** It brings:
  - the `router.toml` schema and a renderer to systemd-networkd and
    nftables;
  - the unattended-upgrades config;
  - a minimal Cockpit page: instance status, live per-link stats, and
    start/stop;
  - backup and restore of `/etc/cygnus`.
- **Aggregator.** Install on Ubuntu 24.04 with systemd units, nftables
  rules and metrics.
- **Verify on a booted Debian 13 VM.** That covers the systemd sandbox and
  watchdog, `OnFailure` alerts, a reboot into a new kernel, and the
  failure-policy routing.
- **Lab additions:**
  - CGNAT emulation (NAT namespace per link, with mapping changes);
  - a garbage-flood test against the aggregator port;
  - per-link probe rates;
  - DUPLICATE's standby-on-cellular behaviour.
