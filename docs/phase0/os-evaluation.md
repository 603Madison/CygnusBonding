# Phase 0: Router OS evaluation

Date: 2026-11-27. Every factual claim is sourced in
[`os-research-sources.md`](os-research-sources.md). Items marked *(lab)*
were demonstrated in this repo. Items marked *(unverified)* are
documentation-based only.

## Recommendation

**Debian 13 "trixie" as an appliance base:**

| Part | Choice |
|---|---|
| Interfaces, DHCP clients, per-WAN tables, policy rules, VLANs | systemd-networkd |
| Firewall, NAT, MSS clamping | nftables |
| Web management UI | Cockpit, plus our own Cockpit page ("Cygnus") |
| Config store | single file `/etc/cygnus/router.toml`, rendered to networkd/nft/cygnusd configs |
| Security updates | unattended-upgrades, with a nightly reboot window |
| Packages | our `.deb`s, built static and dependency-free |

**Runner-up: OPNsense.** It is the better choice *only* if you value a
complete point-and-click firewall GUI over hands-off updates. Choosing it
means accepting a manual major upgrade every 6 months. Its integration story
(MVC plugin with `config.xml`) is the best of the candidates. It loses on
criteria 1, 2 and 4, which you ranked higher.

### Why Debian wins on your priority order

1. **Security updates without intervention.**
   - Debian is the only candidate where OS *and* kernel security fixes apply
     fully unattended by a supported, first-party mechanism. That mechanism
     is unattended-upgrades, run daily by `apt-daily-upgrade.timer` at 06:00
     ± 60 min.
   - It also supports an automatic reboot window for kernel/libc updates.
   - Each release gets 3 years of security support plus LTS to about 5 years:
     trixie has security support until **2028-08-09** and LTS until
     **2030-06-30**.
   - Caveat: Debian's minimal installer does *not* enable unattended-upgrades
     (pkgsel default "none"). The router package enables it (see
     `packaging/apt/52cygnus-unattended`).
2. **Update safety.**
   - Demonstrated on a real Debian 13.8 rootfs with unattended-upgrades 2.12
     *(lab, 12/12 checks)*: [`results/update-test.txt`](results/update-test.txt).
   - **The hazard is real:** unattended-upgrades *holds back* a security
     update if it would remove an installed package. A third-party package
     with a strict library dependency therefore **blocked a Debian security
     update** in the test (scenario A).
   - Our package is a static binary with **no `Depends:`** and never-failing
     maintainer scripts, so it cannot be the thing that holds an update back
     (scenario B).
   - When an OS update makes the package incompatible (scenario C, a kernel
     without tun):
     - the update completes;
     - an alert is raised *before* the reboot;
     - the tunnel unit fails safe (its `ExecStartPre` compatibility check
       fails, so `OnFailure=` raises an alert).
3. **Extension model.** This is the weakest criterion for Debian, described
   honestly below. The integration is native systemd/apt/Cockpit, but we own
   the router-management layer.
4. **Per-WAN binding and performance.** Linux gives the best basis:
   - `SO_BINDTODEVICE` works **unprivileged** since 5.7 *(lab: daemon runs as
     uid 996 with CapEff=0)*.
   - `ip rule oif/from` per-WAN tables and systemd sandboxing.
   - The best userspace-tun performance path (tun GSO/GRO offload, UDP
     GSO/GRO).
   - Kernel MPTCP exists but isn't needed.
5. **Maintenance.**
   - Major releases come every ~2 years. They are a manual but scriptable
     `apt full-upgrade`, and the static `.deb` is release-independent.
   - The main breakage risks are Cockpit page APIs (only `base1` is a
     documented API) and networkd behaviour changes. CI builds and tests
     against Debian testing (forky) to catch both early.

## Scores

The scale is 1 (poor) to 5 (excellent). The weight follows your priority
order.

| Criterion (weight) | Debian 13 + Cockpit | OPNsense 26.7 | OpenWrt 25.12 | VyOS 1.5 / rolling |
|---|---|---|---|---|
| 1. Unattended security updates (5) | **5** | 3 | 1 | 1 |
| 2. Custom package can't block updates (4) | **5** *(lab)* | 3 *(unverified)* | 2 | 1 |
| 3. Native extension model (3) | 3 | **5** | 4 | 2 |
| 4. Per-WAN binding, perf, sandboxing (2) | **5** *(lab)* | 3 | 4 | 4 |
| 5. Maintenance burden (1) | **4** | 3 | 2 | 1 |
| **Weighted total (max 75)** | **68** | 51 | 35 | 24 |

The other candidates (pfSense CE, IPFire, and image-based OSes) are covered
in their own section below.

### Score notes

**1: OPNsense.**
- The "Automatic firmware update" cron job does unattended **minor**
  updates, and reboots for base/kernel.
- **Major** upgrades (twice a year) are manual, and "only the last
  published major branches are supported". Skip one and you stop receiving
  security updates within about 6 months.

**1: OpenWrt.**
- There is no unattended mechanism.
- Kernel and base fixes need a new image and a sysupgrade, which is manual
  or attended.

**1: VyOS.**
- LTS images are subscription-only.
- Free users get rolling or quarterly stream builds, installed as images.
  Nothing is unattended.

**2: OPNsense.**
- Third-party repos are "not supported".
- After the 26.7 major upgrade, users report third-party plugins left
  "orphaned" with missing dependencies. The upgrade itself proceeded, which
  is close to fail-safe. What happens on *minor* updates is unverified.

**2: OpenWrt.** Non-feed packages are lost on sysupgrade, because the ASU
server can't rebuild them in.

**2: VyOS.** Only `/config` survives an image upgrade, so .debs vanish.

**3: OPNsense** has the best model of any candidate:
- MVC models in `config.xml`, so the plugin is in config backups
  automatically;
- configd service control;
- dashboard widgets;
- the firmware plugin page.

**3: OpenWrt.** UCI, LuCI and procd are excellent, and in backups.

**3: VyOS.** Native CLI integration needs a custom image built from vyos-1x
sources.

**3: Debian.** Cockpit gives us the UI shell, login/TLS, the services,
journal, network and terminal pages, and documented `base1` APIs:
- `cockpit.spawn`
- `cockpit.file`
- `cockpit.dbus`

Everything router-specific is ours to build and maintain: WAN/LAN/VLAN
forms, firewall/NAT, DHCP/DNS, backups, and the tunnel UI. Cockpit's own
automatic-updates setting is **dnf-only**; the apt backend is a TODO
upstream. So our page shows and configures unattended-upgrades itself.

**4: FreeBSD-based OSes (OPNsense, pfSense).**
- There is no `SO_BINDTODEVICE`. You use a source-address bind plus a
  forced-gateway route-to rule, or FIBs.
- Userspace tun throughput is a known weak spot: wireguard-go measured about
  329 Mbps on pfSense (vendor data, ~2021). That is uncomfortably close to
  the 400 Mbps target.

### The integration gap with Debian, and how we close it

Integration is your hard requirement, so in concrete terms the "one product"
on Debian is:

- **Management UI:** Cockpit (in Debian main, security-supported) with the
  `cygnus` page. It covers:
  - WAN links: interface, DHCP or static, rates, role;
  - LAN and VLANs;
  - tunnel instances: mode, k/m and per-link parameters;
  - live health and stats per link and per instance, from the daemon's
    status JSON;
  - policy routing (which VLAN uses which tunnel, and what happens when the
    tunnel is down: block or direct);
  - the update status from unattended-upgrades and the compat check;
  - alerts;
  - backup and restore.
- **Config store:** `/etc/cygnus/router.toml`, the single source of truth.
  - `cygnus-render` generates the systemd-networkd, nftables and cygnusd
    instance files from it.
  - It validates first and applies atomically, with a rollback timer like
    OPNsense's "apply with confirmation".
- **Backups:** one tarball of `/etc/cygnus` (keys optionally encrypted with
  a passphrase), downloaded and restored from the UI. It is also included in
  standard `/etc` backup tooling.
- **Service control:** systemd units, `cygnusd@<instance>.service`, with
  start/stop/restart and logs from Cockpit's Services page and our page.

This is real Phase 4 work: roughly what an OPNsense plugin gets for free
*plus* basic router forms. I estimate the router forms (interfaces, DHCP,
firewall basics) at a similar size to the tunnel UI. Advanced firewall
editing (complex rule sets, IDS) will be thinner than OPNsense's. If you
need that, say so: it is the main reason to pick OPNsense instead.

## Updates on the recommended OS, exactly

| What | How | When | Who |
|---|---|---|---|
| Debian security and point updates (incl. kernel) | unattended-upgrades (enabled by `cygnus-router`), origins Debian + Debian-Security | daily, `apt-daily-upgrade.timer` 06:00 ± 60 min, lists refreshed 06:00/18:00 ± 12 h | automatic |
| Reboot for kernel/libc | `Unattended-Upgrade::Automatic-Reboot "true"` at 04:30 (configurable in UI; can be off) | only when `/run/reboot-required` exists | automatic |
| cygnusd / cygnus-router updates | same mechanism, from our signed apt repo (origin "Cygnus") | daily | automatic (can be set to manual in UI) |
| Debian major release (13 → 14) | documented `cygnus-release-upgrade` (sources switch + full-upgrade + compat check); one command, or a button in the UI | every ~2 years; trixie security to 2028-08-09, LTS to 2030-06-30 | you, once per ~2 years, with ≥1 year of overlap |

### Fail-safe behaviour

What happens if a Debian update ever breaks cygnusd:

- The update still installs, because nothing of ours can hold it back.
- The dpkg hook runs `compat-check` (selftest, tun support in the running
  *and* newly installed kernels, nftables present) and raises an alert. The
  alert goes to:
  - the journal at priority crit;
  - the UI alert log;
  - optional user hooks such as email or a webhook.
- On the next start, the tunnel unit's `ExecStartPre=compat-check --unit`
  fails, so the unit fails and `OnFailure=` raises an alert.
- Policy routing then applies each instance's configured failure policy:
  `block` (fail closed) or `direct` (fall back to plain WAN). This lands in
  Phase 1.
- The aggregator independently exports `cygnus_session_established 0`.

## Other candidates considered

- **pfSense CE 2.9:**
  - packages come only from Netgate's repo, and other repos "may result in
    … unbootable systems";
  - it is FreeBSD-based, so it has the same issues as OPNsense;
  - the release gap is about 2 years.
  - Rejected.
- **IPFire 2.29:**
  - Core Updates are applied with a manual Pakfire button, and no automatic
    update could be verified;
  - its add-on model is weak.
  - Rejected.
- **Image-based OSes** with automatic atomic updates and rollback, such as
  Fedora IoT/CoreOS (rpm-ostree) and NixOS `system.autoUpgrade`. These are
  attractive for update safety, but they have the *opposite* failure mode:
  - a layered package or a custom derivation that fails to resolve or build
    **blocks the whole OS update**;
  - Fedora's support window is only about 13 months;
  - neither has a router management UI.
  - Not researched in depth; mentioned so you know they were considered.
- **Ubuntu 24.04 instead of Debian:**
  - Cockpit is in *universe* on Ubuntu, so it gets community-only security
    support without Ubuntu Pro.
  - Debian's security team covers all of main, including Cockpit.
  - Debian is preferred for that reason. The aggregator stays on Ubuntu
    24.04 as you specified, and only needs packages from main.
