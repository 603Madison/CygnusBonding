# Router OS research: cited facts (collected 2026-11-27)

Raw fact sheet behind `os-evaluation.md`. Each item gives its source URL and,
where known, the date of the source. "NF" means not found.

## OPNsense
- 26.7 released 2026-07-15. Based on FreeBSD 15.1-RELEASE-p1. Point releases
  about every 2 weeks (26.7.10 on 2026-11-24).
  https://docs.opnsense.org/releases/CE_26.7.html
- 26.1 released 2026-01-28. Last point release 26.1.11 (2026-07-01). No
  explicit end-of-life statement.
  https://docs.opnsense.org/releases/CE_26.1.html
- "two major releases each year, which receive minor updates about every two
  weeks." https://docs.opnsense.org/manual/updates.html
- Security policy: "only the last published major branches are supported in
  terms of security updates." https://github.com/opnsense/core/security
- The cron job "Automatic firmware update" (`configctl firmware auto-update`)
  is documented as "Perform a minor update if applicable."
  https://docs.opnsense.org/manual/settingsmenu.html
  - It runs `rc.firmware -r 1500`. Major upgrades happen only with the hidden
    `ALLOW_RISKY_MAJOR_UPGRADE` setting.
  - It reboots after base/kernel updates.
  - Sources:
    https://github.com/opnsense/core/blob/master/src/opnsense/service/conf/actions.d/actions_firmware.conf
    and https://github.com/opnsense/core/blob/master/src/etc/rc.firmware.subr
- Plugin model: MVC with XML models stored in config.xml (and so in
  backups), configd actions, Jinja templates, and dashboard widgets.
  - https://docs.opnsense.org/development/architecture.html
  - https://docs.opnsense.org/development/frontend/models.html
  - https://docs.opnsense.org/development/frontend/dashboard.html
- "Adding (FreeBSD, ..) repositories in /usr/local/etc/pkg/repos/ manually is
  not supported and usually lead to unexpected issues."
  https://docs.opnsense.org/manual/software_included.html
- The 26.7 upgrade notes say "third party repositories may interfere with
  your upgrade experience". In practice the upgrade finished and left
  third-party plugins "orphaned" with missing dependencies, which users
  removed by hand.
  https://forum.opnsense.org/index.php?topic=52379.0 (2026-07)
- FreeBSD has no SO_BINDTODEVICE. Alternatives are SO_SETFIB / net.fibs, or
  a source-address bind combined with OPNsense's forced-gateway route-to rule.
  - https://man.freebsd.org/setfib/2
  - https://docs.opnsense.org/manual/firewall_settings.html
- Userspace WireGuard (wireguard-go) on FreeBSD measured about 329 Mbps
  (36% of line rate). This is a vendor measurement from about 2021.
  https://www.netgate.com/blog/wireguard-in-pfsense-2-5-performance

## Debian
- 13 "trixie": released 2025-08-09. Security support until 2028-08-09, LTS
  until 2030-06-30. 13.8 released 2026-11-21.
  https://www.debian.org/releases/trixie/
- 12 "bookworm": security support ended 2026-07-11. LTS until 2028-06-30.
  https://www.debian.org/releases/bookworm/
- 14 "forky": no official freeze dates yet (NF).
- unattended-upgrades is not enabled by default on a minimal installer
  install (pkgsel defaults to "none").
  https://sources.debian.org/src/pkgsel/0.85/debian/pkgsel.templates
- Timers: apt-daily runs at 06:00 and 18:00 with a 12 h random delay.
  apt-daily-upgrade runs at 06:00 with a 60 min random delay.
  https://salsa.debian.org/apt-team/apt/-/tree/main/debian (main branch)
- unattended-upgrades behaviour:
  - "Every upgrade step is checked first and held back if it would remove a
    package."
  - It "will not install packages that require dependencies that can't be
    fetched from allowed origins."
  - Automatic-Reboot is off by default and can be set to a fixed time.
  - Source: https://github.com/mvo5/unattended-upgrades
- Cockpit:
  - It is in Debian main and gets DSAs. trixie-security ships
    337-1+deb13u2. https://tracker.debian.org/pkg/cockpit
  - Its "automatic updates" UI supports dnf only (the source has
    "// TODO: apt backend").
    https://github.com/cockpit-project/cockpit/blob/main/pkg/packagekit/autoupdates.jsx
  - Only explicitly documented APIs (base1: spawn, file, dbus) are stable.
    https://docs.cockpit-project.org/cockpit-guide/362/guide/development.html
- Ubuntu 24.04: cockpit is in universe, which gets community-only security
  support unless you have Ubuntu Pro.
  - https://launchpad.net/ubuntu/+source/cockpit
  - https://documentation.ubuntu.com/security/docs/security-updates/

## OpenWrt
- 25.12.0 released 2026-03-05. It switched to apk and installs attended
  sysupgrade by default. 25.12.6 released 2026-10-18.
  https://lists.openwrt.org/pipermail/openwrt-devel/2026-March/044621.html
- 24.10 security updates ended September 2026, about 6 months after the next
  release.
- There is no official unattended update mechanism. The ASU server can't
  rebuild images with packages that aren't in its feeds.
  https://forum.openwrt.org/t/luci-attended-sysupgrade-support-thread/230552/491

## VyOS
- 1.5 LTS went GA 2026-03-31. LTS images are for subscribers only. LTS source
  stopped being public after 1.4.1. Free options are quarterly "stream"
  builds and nightly rolling builds.
  - https://vyos.net/get/stream/
  - https://blog.vyos.io/vyos-1.4.1-release
- Updates are image-based (`add system image`). Only /config carries over,
  so apt-installed .debs are lost.
  - https://docs.vyos.io/en/latest/installation/update.html
  - https://vyos.dev/T6433

## Others
- pfSense CE 2.9.0 released 2026-08-20. Packages come only from Netgate.
  Other repositories "may result in failed package installations, upgrades,
  or unbootable systems."
  https://docs.netgate.com/pfsense/en/latest/packages/index.html
- IPFire: Core Updates roughly monthly, applied by a manual Pakfire button.
  https://www.ipfire.org/docs/configuration/ipfire/pakfire

## Not verified
- OPNsense behaviour for third-party packages during minor updates.
- OpenWrt 25.12 end-of-life date.
- What VyOS's "automated upgrades" feature is.
- A controlled tun(4) throughput comparison between FreeBSD and Linux.
