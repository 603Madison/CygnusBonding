# CLAUDE.md: project handoff for future sessions

**Cygnus** is an integrated multi-WAN router with a bonding tunnel. Three WAN
links (cable, Starlink, cellular) run to an aggregator VM at the colo, with
three modes: `duplicate`, `bond_failover` and `bond_fec`. Multiple instances
run at once, each selected per VLAN by policy routing.

The owner works in **phases and reviews after each**. Never report a phase
complete without test output, and flag anything unverified.

## Current state (update this section at the end of every session)

- **Phase 0 (OS selection + feasibility spike): done, awaiting review.**
  The report is `docs/phase0/REPORT.md`.
- **Chosen OS:** Debian 13 trixie as an appliance (systemd-networkd +
  nftables + Cockpit + our `cygnus` Cockpit page). The reasoning is in
  `docs/phase0/os-evaluation.md`.
- **Aggregator:** Ubuntu 24.04 with systemd units (no Podman).
- **Next:** Phase 1, DUPLICATE end-to-end with minimal router UI
  integration. Open questions for the owner are listed in REPORT.md under
  "Questions"; check whether they've been answered before starting.

## Layout

| Path | What |
|---|---|
| `daemon/` | Rust daemon `cygnusd` (one binary for client and server). Pinned toolchain in `daemon/rust-toolchain.toml`; `Cargo.lock` committed. |
| `daemon/src/wire.rs` | Wire format. All parsers must be panic-free (fuzzed). |
| `daemon/src/crypto.rs` | Noise IKpsk2 via snow, stateless transport, mac1. **No custom crypto. Don't add any.** |
| `daemon/src/engine.rs` | Threads, schedulers per mode, rx path, probes, status/metrics. |
| `daemon/src/link.rs` | Link health state machine (probing, DOWN/DEGRADED/UP, probation). |
| `daemon/src/fec.rs`, `daemon/src/reorder.rs`, `daemon/src/replay.rs` | FEC (RS erasure), adaptive reorder buffer, sliding window. |
| `daemon/tests/malformed.rs` | Malformed-input tests (stable). |
| `daemon/fuzz/` | cargo-fuzz targets (nightly). |
| `lab/lab.sh` | Netns lab: `up`, `start <mode>`, `impair <link> ...`, `profile`, `status`, `down`. |
| `lab/netemu/` | Userspace impairment bridge, used when the kernel lacks `sch_netem`. **The Claude Code cloud sandbox kernel has no netem.** |
| `lab/failover.py`, `lab/throughput.py`, `lab/check_results.py` | Measurement harnesses and CI thresholds. |
| `packaging/` | Static `.deb` builder, systemd units, compat-check, alert, apt hooks. |
| `updatetest/run.sh` | Debian unattended-upgrades update-safety test (debootstrap rootfs). |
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
- **Process:**
  - Don't create PRs unless asked.
  - Develop on the session branch given by the harness.
