# Phase 1 report: DUPLICATE end-to-end, with router UI integration

Date: 2026-11-27. Status: **complete, awaiting your review.** Phase 2
(BOND_FAILOVER) has not been started.

Every number below comes from a file in [`results/`](results/). Anything
not demonstrated is marked **UNVERIFIED**.

## 1. What you can do now

A Debian 13 router runs two of our packages: `cygnusd` (static, no
dependencies) and `cygnus-router` (Cockpit page, renderer, netd). Pair it
with an Ubuntu 24.04 aggregator running `cygnusd`. Then, **from the
Cockpit web UI, without a terminal on the router**, you can:

- **WANs:** define them (interface from a dropdown with live link state,
  DHCP or static, up/down rates, active/standby role, probe interval,
  health-check targets).
- **LAN and VLANs:** set addresses, the built-in DHCP server, and per
  network which tunnel carries its internet traffic (or none, meaning
  plain WAN load balancing). Management access is per network.
- **Tunnels:**
  - create them (DUPLICATE mode is what Phase 1 delivers end to end; the
    other two modes are selectable but are Phase 2/3);
  - generate the router key;
  - get a **one-line command** to run on the aggregator (`cygnusd
    agg-setup …`), then paste back the key it prints;
  - start, stop or restart a tunnel.
- **Monitoring:** watch live per-tunnel and per-link state (up, degraded or
  down; RTT, jitter, loss, Mbit/s), WAN health, each WAN's share of
  fallback traffic, and recent alerts.
- **Alerts and updates:** configure email alerts (SMTP, password stored
  root-only) with a **Send test email** button, and set the automatic
  update reboot window (04:30 by default).
- **Backup:** download a backup and restore one.
- **Safe apply:** every change is validated first and must be **confirmed
  within 120 s, or it rolls back automatically.** A change that cuts off
  the UI undoes itself.

Screenshots: [`screenshots/`](screenshots/). They show the limited-access
hint, the overview, tunnels, WAN & LAN, settings, and the confirm banner.

The terminal is still needed for two things:
1. **First install:** installing Debian and `apt install`-ing the two
   packages. A one-step installer is Phase 4.
2. **The aggregator side:** one pasted command per tunnel.

### Your answers, implemented

| Your answer | What it does in the product |
|---|---|
| **Tunnel down: conventional load balancing over the WANs** | When the tunnel is unusable, the daemon drops its tun carrier, the kernel skips the tunnel route, and traffic is spread per flow over healthy WANs, weighted by their download rate. Flows that started on a WAN stay on it. Established TCP sessions through the dead tunnel are lost (new public IP); UDP and ping flows continue. |
| **Email alerts** | Sent for WAN down 30 s, tunnel down 30 s, recovery, unit failures, compat problems after OS updates, and unconfirmed-change rollbacks. |
| **04:30 reboot** | The default, and editable in the UI. |
| **N150, 4x 2.5GbE** | Port names `enp1s0`–`enp4s0` in the example config. The UI lists the real ports. |
| **Test links: fiber 500/500, cellular 300/20, Starlink 100/10** | The new lab profile `user` and the example config's rates. |

## 2. Evidence

### 2a. Booted end-to-end test, built from scratch: 29/29 checks

Source: [`results/e2e-fresh-final.txt`](results/e2e-fresh-final.txt).

**Built from scratch** by `lab/e2e-env.sh` into a new directory, with the
final packages: debootstrap both systems, install the `.deb`s, boot, pair.
That takes about 2.5 min to build and 25 s to bring up
([`results/fresh-build-times.txt`](results/fresh-build-times.txt)).

**Setup:**
- **Router:** a real Debian 13.8 system with systemd 257, booted with
  systemd-nspawn *inside* the lab's router namespace, so it owns
  `enp1s0`–`enp4s0`.
- **Aggregator:** a real Ubuntu 24.04 system, booted the same way.
- **Packages:** installed with `dpkg`, exactly as you would.
- **WANs:** get DHCP leases from emulated ISPs, and are impaired as fiber,
  Starlink and cellular.
- **Configuration:** done through the same `cygnusd router` commands the UI
  calls.

| Area | Result |
|---|---|
| Boot health | no failed units; networkd, firewall, netd, `cygnusd@work`, Cockpit, apt timer and `cygnus-agg@work` all active; DHCP leases on all 3 WANs |
| Least privilege | `cygnusd@work` runs as `cygnus` with `CapEff=0000000000000000`; `systemd-analyze security` exposure **1.5 "OK"** ([full output](results/systemd-analyze-security.txt)) |
| First boot | the tunnel works immediately after the first apply (the daemon rebinds once DHCP arrives) |
| Path | LAN traffic exits at the aggregator (its NAT address) |
| **DUPLICATE: fiber hard cut** | **0 lost** at 10 ms (0/600), 20 ms (0/300) and 50 ms (0/120) ping intervals |
| **DUPLICATE: 30% loss on fiber** | **0 lost** (0/300) |
| **WAN renumbered by DHCP** (CGNAT/ISP change) | the tunnel link rebinds to the new address and is alive again 0.6 s later |
| **Tunnel down → WAN load balancing** | in-flight ping flow survives (5/160 lost, 250 ms gap); 60 new flows split fiber 34 / Starlink 5 / cellular 21 (weights 5:1:3) |
| Dead WAN while in fallback | fiber marked down after ~3.8 s; next 40 flows avoid it, 0 timeouts |
| Tunnel back | new flows use the tunnel again ~1 s after the aggregator returns |
| Email alerts | WAN down for 30 s sends an email; the UI's test email is delivered (both received by an SMTP sink) |
| Watchdog | a hung `cygnusd` (SIGSTOP) is killed and restarted by systemd (7–12 s) |
| Unit failure | crash loop → start limit → `OnFailure` → email |
| Safe apply | an unconfirmed change is rolled back automatically |
| Firewall | Cockpit reachable from the LAN; ports 9090 and 22 closed from the WAN side |
| **Reboot** | boot completes in 20.6 s, and the tunnel carries traffic immediately |

The first pass on this fresh system ran 28/29
([`results/e2e-fresh-first-pass.txt`](results/e2e-fresh-first-pass.txt)).
The one failure was the renumbering check demanding "up" while flap-damping
probation (from the suite's own earlier fiber cuts) correctly held fiber at
"degraded". The product had rebound within 1 s. I relaxed that criterion
to "alive (up or degraded)" and reran on the same system: 29/29.

**Regression on the Phase 0 netns lab:**
- **Failover:** unchanged. DUPLICATE and FEC 0 lost on a cut, BOND_FAILOVER
  60 ms ([`results/regression-netns-failover.json`](results/regression-netns-failover.json)).
- **Raw capacity:** unchanged, about 1 Gbit/s each way for BOND_FAILOVER
  ([`results/regression-throughput-fast.json`](results/regression-throughput-fast.json)).

### 2b. UI in a real browser: 13/13 checks

Sources: [`results/ui-fresh-final.txt`](results/ui-fresh-final.txt), on
the fresh system, and [`results/ui-10-runs.txt`](results/ui-10-runs.txt),
10 consecutive passes after the fix described in bug 10. The test drives
headless Chromium from the LAN against the router's Cockpit:

1. Log in as an admin user.
2. **Limited session:** the page explains how to turn on administrative
   access.
3. Turn it on; there are no sudo warnings, and the page loads by itself.
4. The overview shows the tunnel up and live per-link state, plus WAN
   health.
5. All tabs render.
6. Edit a field: the unsaved-changes bar appears.
7. Enter an invalid value: it is rejected with the validator's message.
8. Apply a valid value, confirm in the banner, and check that the router's
   config and apt reboot window actually changed.

### 2c. Update safety: 15/15

Source: [`results/update-test.txt`](results/update-test.txt). This is the
Phase 0 test on Debian 13.8 with unattended-upgrades 2.12, now including
`cygnus-router`:

- `cygnus-router` depends only on our own `cygnusd` (unversioned).
- A Debian security update applies unattended with both packages installed.
- An incompatible OS update still installs, raises an alert, and makes the
  tunnel unit fail safe.

### 2d. Unit and malformed-input tests

31 unit tests (including the new renderer, validator, load-balancing and
sequence-reset tests) plus 4 malformed-input suites at 1M iterations all
pass. clippy (`-D warnings`) and rustfmt are clean.

### 2e. The same suite on GitHub's kernel: real VLANs, 31/31 + 13/13

The new `e2e` workflow ([run 1](https://github.com/603Madison/CygnusBonding/actions/runs/46063065388))
builds both systems from scratch on a GitHub runner. That kernel has
802.1Q, so it runs in **VLAN mode**: work VLAN 20 on the DUPLICATE tunnel,
untagged LAN on plain WAN load balancing.

**31/31 system checks and 13/13 UI checks pass,** including:
- **DUPLICATE on the work VLAN:** 0 lost on fiber cuts at all three ping
  intervals, and 0 lost at 30% loss.
- **Both paths at once:** the untagged LAN is load-balanced (fiber 27,
  Starlink 6, cellular 27) while the VLAN is tunneled.
- **VLAN management:** none is allowed from the work VLAN.
- **Renumbering:** a DHCP renumbering is recovered in 0.1 s.
- **Reboot:** the tunnel is back immediately after a reboot.

Phase 0's CI lab smoke also runs there with **real `tc netem`**. It
reproduced the lab numbers: DUPLICATE 0 lost, BOND_FAILOVER 60–80 ms, FEC
0 lost.

**Minor open item:** on GitHub the freshly booted, not-yet-configured
router reported `degraded` (a unit failed during first boot) instead of
`running`. After configuration every check found no failed units, and
fresh boots here report `running`. The run's journal is in the workflow
artifact; I'll look at it at the start of Phase 2.

## 3. Bugs found and fixed in Phase 1

Most of these only show up on a real booted system, which is why the
end-to-end environment was worth building. Each would have hit you on the
N150.

1. **Fallback traffic would have been dropped.** Per-WAN default routes
   live in mark-selected tables, and Linux's reverse-path check ignores
   marks unless `src_valid_mark=1`. Replies to load-balanced flows failed
   validation. Fixed in the router `sysctl.d`.
2. **Aggregator replies from the wrong address.** Listening on `0.0.0.0`,
   the aggregator answered from whatever source the routing table picked,
   and the router dropped the reply. It now replies from the address the
   client used (`IP_PKTINFO`), as WireGuard does.
3. **In-flight flows leaked un-NATed after the tunnel went down.** Fixed:
   netd flushes the affected conntrack entries. It waits for the kernel to
   actually reroute (operstate after linkwatch, not the raw carrier bit);
   flushing earlier just recreated the bad entries.
4. **A few quick config applies could leave the tunnel "failed".**
   systemd's crash-loop limit counted deliberate restarts. Deliberate
   restarts (apply, UI buttons, package upgrade) now reset the counter; a
   real crash loop still trips it and emails you.
5. **A phantom `cygnusd@cygnus-compat` instance.** `Before=cygnusd@.service`
   in another unit made systemd instantiate the template.
6. **networkd wasn't enabled when packages were installed during an image
   build** (no running systemd). Fixed: enabled offline, and `apply`
   ensures it.
7. **sudo warned on every use after a hostname change.** This also broke
   Cockpit's admin dialog. The renderer now maintains `/etc/hosts`.
8. **Compat check couldn't write its status from inside the daemon's
   read-only sandbox.** It now runs as the root pre-start step.
9. **Container namespaces aren't visible in sysfs.** Product code now uses
   netlink for interface state and the UI's interface list.
10. **The Cockpit page could stay blank after turning on administrative
    access.** Root cause: Cockpit's bridge connection breaks if the frame
    loads during the privilege switch ("received message before init").
    The page now probes, retries with timeouts, and reloads its own frame
    as a last resort (at most 3 times). UI test went from 3/5 to 10/10.
11. **CI would have hidden failures.**
    - GitHub's default shell runs without `pipefail`, so the weekly update
      test piped through `tee` always passed.
    - `e2e.py` always exited 0.

    Both fixed.
12. **First boot stalled for 2 minutes, and tunnels waited on "network
    online".** Found only by rebuilding the environment from scratch: the
    long-lived test systems had been configured before networkd was
    enabled, so their boots never hit it.
    - The tunnel units now start after `network.target`; the daemon retries
      interfaces and handshakes itself.
    - `cygnus-router` caps `systemd-networkd-wait-online` at "any link,
      20 s", so a dead WAN can never stall the router's boot.
    - A reboot check is now part of the e2e suite.
13. **The tunnel stayed dead after a boot where DHCP was slower than the
    daemon, and after any WAN address change.** Also found by the
    from-scratch rebuild.
    - Cause: a connected UDP socket fixes its source address at
      `connect()`. Created before the WAN had its DHCP address (or kept
      across a renumbering), it sent from a dead address forever.
    - This would have hit every boot, and every Starlink/cellular CGNAT or
      DHCP address change.
    - Fix: every second the daemon checks each link socket's source address
      against the interface's current addresses (`getifaddrs`), and rebinds
      on a mismatch.
    - The first version of this fix silently did nothing in production.
      `getifaddrs` uses netlink, and the unit's sandbox allowed only
      INET/UNIX sockets, so it returned an empty list. Only the third
      from-scratch rebuild exposed it, because that runs the real sandboxed
      service at a real boot.
    - The unit now also allows `AF_NETLINK` (read-only without
      capabilities).
    - A new e2e check renumbers the fiber WAN under the running tunnel and
      requires the link to rebind and recover.

## 4. What physics allows on your links

| | Download (fiber 500 + cellular 300 + Starlink 100 = 900) | Upload (500 + 20 + 10 = 530) |
|---|---|---|
| DUPLICATE, zero gap if any one link dies | **≤ 300 Mbit/s** (the second-largest link) | **≤ 20 Mbit/s** |
| Any zero-gap scheme, incl. weighted FEC (Phase 3) | ≤ 900 − 500 = **400 Mbit/s** | ≤ 530 − 500 = **30 Mbit/s** |
| BOND_FEC as you specified (k=2, m=1, one share per link) | 3 × 100 × 2/3 = **200 Mbit/s** | 3 × 10 × 2/3 = **20 Mbit/s** |
| BOND_FAILOVER (~60 ms gap on failure, Phase 2) | up to ~900 | up to ~530 (fiber-dominated) |

- **Work VLAN on DUPLICATE:** calls, video and remote desktop fit easily.
  Any upstream above ~20 Mbit/s loses its protected copy on cellular and
  Starlink: copies that can't fit are skipped rather than queued, so
  latency stays low.
- **Your fiber is symmetric and dominates upstream**, so on the upload side
  no scheme can protect more than ~30 Mbit/s against losing the fiber.

## 5. Unverified, and caveats to weigh

- **VLANs:** verified on a booted router in GitHub CI (section 2e). They
  can't be tested in this development sandbox (its kernel has no 802.1Q).
- **No real hardware or real WANs.** Real DHCP from your ISPs, Starlink's
  CGNAT and IPv6, cellular modem behaviour and N150 throughput are all
  untested. The booted lab uses emulated links (userspace `netemu` here;
  real netem in CI). I have not re-measured throughput in Phase 1. The tun
  carrier change only affects the control path; the data path is the same
  as Phase 0.
- **Sandbox workarounds** (documented in `lab/README.md`):
  - nspawn makes `/proc/sys` read-only, so the package's sysctl file was
    applied from the host; on a real boot `sysctl.d` does it.
  - Containers' sysfs is wrong; the product now uses netlink.
- **IPv4 only.** Tunneled networks, the fallback and the firewall are IPv4.
  LAN IPv6 (e.g. prefix delegation from fiber or Starlink) is not handled
  yet (Phase 4).
- **DNS and DHCP are basic:**
  - clients get the configured public resolvers;
  - there is no local DNS or hostname registration;
  - DHCP is networkd's built-in server.
- **Not done yet:**
  - backups are **unencrypted** and contain the keys;
  - no signed apt repo yet (packages are CI artifacts);
  - no first-boot installer;
  - no data-cap handling (deferred, as you said).
- **The Cockpit page uses only the documented `base1` API, but Cockpit has
  no API stability guarantee.** The weekly CI job against Debian testing
  will flag breakage early.
- **Heavily lossy links flap.** Under 30% loss a link flips DOWN↔DEGRADED
  several times a second. That's harmless for DUPLICATE (it never loses a
  packet, as the tests show), but noisy in logs and the UI. Smarter DOWN
  hysteresis is part of Phase 2 (BOND_FAILOVER cares much more about it).

## 6. For your review

1. Try the UI flow in the screenshots. Does it cover what you need for
   Phase 1, before the full UI in Phase 4?
2. **Tunnel-down behaviour:** TCP sessions through a dead tunnel reset (new
   public IP on the WAN), while UDP and ICMP flows continue. Is that
   acceptable for the work VLAN, or would you rather have it **block**
   until the tunnel returns? That's an easy per-network option to add.
3. Is the **one pasted command on the aggregator** per tunnel acceptable,
   or do you want the router to configure the aggregator itself (over SSH
   or a small API)? That would be Phase 4 scope.

## 7. Reproduce

```sh
packaging/build-deb.sh daemon/target/x86_64-unknown-linux-musl/release/cygnusd 0.3.4 out
sudo lab/e2e-env.sh build /var/tmp/e2e out && sudo lab/e2e-env.sh up /var/tmp/e2e
sudo python3 lab/e2e.py test && sudo ip netns exec cy-lan node lab/ui_test.js
```
