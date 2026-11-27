# CLAUDE.md: project handoff for future sessions

**Cygnus** is an integrated multi-WAN router with a bonding tunnel. Three WAN
links (cable, Starlink, cellular) run to an aggregator VM at the colo, with
three modes: `duplicate`, `bond_failover` and `bond_fec`. Multiple instances
run at once, each selected per VLAN by policy routing.

The owner works in **phases and reviews after each**. Never report a phase
complete without test output, and flag anything unverified.

## Current state (update this section at the end of every session)

- **Phase 0 (OS selection + feasibility spike): done and reviewed.**
  Report: `docs/phase0/REPORT.md`.
- **Phase 1 (DUPLICATE end-to-end + minimal router UI): done, awaiting the
  owner's review.** Report: `docs/phase1/REPORT.md`.
- **Next: Phase 2 (BOND_FAILOVER).** Check the Phase 1 report's "For your
  review" list first. Also look at why the fresh GitHub e2e router booted
  `degraded` before configuration (journal in the e2e workflow artifact).
- **Owner's answers (Phase 0 questions):**
  - Hardware: Intel N150 mini-PC with 4x 2.5GbE (`enp1s0`..`enp4s0`).
  - Test links: fiber 500/500, cellular 300/20, Starlink 100/10. No data
    caps for now; data limits are a late-stage item.
  - Aggregator: 4 vCPUs on an Epyc 7313 (can grow); colo 1G/1G.
  - Tunnel down: conventional load balancing across the WANs. Implemented:
    carrier signal + netd + nft marks.
  - Alerts: email. Implemented: msmtp.
  - Reboot window: 04:30 is OK.
  - UI: Cockpit is fine if most basic tasks avoid the terminal.
- **Chosen OS:** Debian 13 trixie appliance: systemd-networkd, nftables,
  Cockpit, and our packages `cygnusd` (static, no Depends) and
  `cygnus-router` (Depends only on cygnusd).
- **Aggregator:** Ubuntu 24.04 with systemd units; set up with
  `cygnusd agg-setup` (a one-liner shown in the router UI).

## Layout

| Path | What |
|---|---|
| `daemon/` | Rust daemon `cygnusd` (one binary for client and server). Pinned toolchain in `daemon/rust-toolchain.toml`; `Cargo.lock` committed. |
| `daemon/src/wire.rs` | Wire format. All parsers must be panic-free (fuzzed). |
| `daemon/src/crypto.rs` | Noise IKpsk2 via snow, stateless transport, mac1. **No custom crypto. Don't add any.** |
| `daemon/src/engine.rs` | Threads, schedulers per mode, rx path, probes, status/metrics. |
| `daemon/src/link.rs` | Link health state machine (probing, DOWN/DEGRADED/UP, probation). |
| `daemon/src/router.rs` | Router config model (`/etc/cygnus/router.json`), validation, renderer (networkd/nft/instances/msmtp/apt), apply/confirm/rollback, keys, `agg-setup`. |
| `daemon/src/netd.rs` | Router network helper: WAN health, fallback LB slots, table 99, conntrack flush on tunnel transitions, alerts. |
| `packaging/cockpit/cygnus/` | Cockpit page (vanilla JS, base1 API only; every write goes through `cygnusd router`). |
| `daemon/src/fec.rs`, `daemon/src/reorder.rs`, `daemon/src/replay.rs` | FEC (RS erasure), adaptive reorder buffer, sliding window. |
| `daemon/tests/malformed.rs` | Malformed-input tests (stable). |
| `daemon/fuzz/` | cargo-fuzz targets (nightly). |
| `lab/lab.sh` | Netns lab: `up`, `start <mode>`, `impair <link> ...`, `profile`, `status`, `down`. |
| `lab/netemu/` | Userspace impairment bridge, used when the kernel lacks `sch_netem`. **The Claude Code cloud sandbox kernel has no netem.** |
| `lab/failover.py`, `lab/throughput.py`, `lab/check_results.py` | Measurement harnesses and CI thresholds. |
| `packaging/` | Static `.deb` builder, systemd units, compat-check, alert, apt hooks. |
| `updatetest/run.sh` | Debian unattended-upgrades update-safety test (debootstrap rootfs); pass the router .deb as the 4th argument. |
| `lab/e2e-env.sh`, `lab/e2e.py`, `lab/ui_test.js`, `lab/nspawn.sh` | Booted end-to-end environment (Debian router + Ubuntu aggregator containers), 27 system checks, 13 browser checks. |
| `docs/` | `ARCHITECTURE.md`, `SECURITY.md` (threat model, vuln process), `phase0/` (evaluation, sources, results, report). |

## How to build, test and measure

```sh
cd daemon && cargo test --release                 # unit + malformed tests
cargo build --release                             # lab binary
cargo build --release --target x86_64-unknown-linux-musl   # static, for packaging
(cd lab/netemu && cargo build --release)
sudo useradd -r -M -s /usr/sbin/nologin cygnus    # once
sudo lab/lab.sh up && sudo lab/lab.sh start bond_failover
sudo python3 lab/failover.py --modes duplicate --intervals 20 --scenarios cut
sudo python3 lab/throughput.py --profiles fast --modes bond_failover
packaging/build-deb.sh daemon/target/x86_64-unknown-linux-musl/release/cygnusd 0.1.0 out
sudo debootstrap --variant=minbase --include=unattended-upgrades,dpkg-dev,apt-utils,nftables,iproute2 trixie /tmp/trixie http://deb.debian.org/debian
sudo updatetest/run.sh /tmp/trixie out/cygnusd_0.1.0_amd64.deb /tmp/ut
```

## Sandbox gotchas (Claude Code cloud container)

- There is no `sch_netem`, fq, cake or clsact. `lab.sh` auto-selects
  `netemu`.
- `/dev/net/tun` is mode 0600 here. `lab.sh up` sets it to 0666, which is
  Debian's default.
- veth TX checksum offload breaks AF_PACKET bridging (`UdpInErrors`), so the
  lab turns `tx` offload off on bridged veths.
- 4 vCPUs are shared by both daemons, three emulators and iperf, so
  throughput numbers from here understate real hardware. Say so when
  reporting.
- Don't rebuild `daemon/target/release/cygnusd` while a lab measurement is
  running: the harness restarts daemons per run and would mix binaries.
- **No 802.1Q, macvlan only.** VLANs can't be booted-tested here; the e2e
  test runs without them. `E2E_VLAN=1` in GitHub CI covers them.
- **nspawn containers:**
  - `/proc/sys` is read-only, so `lab.sh` applies the router sysctl file
    into `cy-rtr` from the host.
  - sysfs shows the host's interfaces, so use netlink, never
    `/sys/class/net`, in product code.
  - `/tmp` is a fresh tmpfs, so copy packages via `/var/tmp`.
- **systemd sandboxes fail silently.** `RestrictAddressFamilies` without
  `AF_NETLINK` makes `getifaddrs`/`ip` queries return nothing. Anything
  that runs inside a unit must be tested *in the unit*, on a booted system
  (`lab/e2e-env.sh`), not just in the netns lab.
- **Rebuild the e2e environment from scratch before reporting**
  (`lab/e2e-env.sh build` into a new directory). Long-lived test systems
  hid three first-boot bugs in Phase 1.
- **Safety check.** Don't put `rm` with shell variables inside `sh -c` or
  complex heredocs. The built-in check blocks it; use literal paths.
- **Process matching.** `pgrep -f "<pattern>"` matches the shell running
  the wait loop too. Wait on files instead.

## Rules the owner set (keep them)

- **Security updates:**
  - Debian security updates must apply unattended.
  - Our packages must **never** block them: static binaries, **no
    `Depends:`**, maintainer scripts that never fail, and hooks that only
    alert.
  - `updatetest/run.sh` proves this. Keep it passing on trixie, forky and
    sid (weekly CI).
- **Daemon privileges:**
  - The daemon runs as `cygnus` with **zero capabilities**.
  - Root-only steps go in `ExecStartPre=+` helpers.
  - Keep the systemd sandbox options.
- **Implementation choices:**
  - Memory-safe language (Rust).
  - Established crypto only (Noise via snow, ring AEAD).
  - Pinned versions.
  - Tests for network-facing code.
- **Packages:**
  - Router behaviour that a boot must set up goes in packaged config files
    (`sysctl.d`, units), not in lab scripts.
  - Deliberate restarts call `systemctl reset-failed` first; StartLimitBurst
    otherwise counts them.
- **Process:**
  - Don't create PRs unless asked.
  - Develop on the session branch given by the harness.
