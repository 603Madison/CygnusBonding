#!/bin/sh
# Build cygnusd_<version>_<arch>.deb (daemon + aggregator) and
# cygnus-router_<version>_all.deb (router integration) from a static binary.
#   packaging/build-deb.sh <path/to/static/cygnusd> <version> <outdir>
#
# Update-safety rules enforced here (see docs/UPDATES.md):
#  * no Depends: at all. The binary is static (musl), so no OS library
#    update can ever conflict with this package, and unattended-upgrades
#    (which holds back any update that would remove a package) can never
#    be blocked by it.
#  * maintainer scripts never fail (set +e, `|| true`): a broken postinst
#    would leave dpkg in a half-configured state and stall later upgrades.
#  * the dpkg Post-Invoke hook only reports (always exits 0).
set -eu
BIN=$1 VER=$2 OUT=$3
HERE=$(cd "$(dirname "$0")" && pwd)
ROOT=$(dirname "$HERE")
ARCH=${ARCH:-$(dpkg --print-architecture)}
file "$BIN" | grep -q "static" || { echo "refusing: $BIN is not statically linked" >&2; exit 1; }
W=$(mktemp -d)
trap 'rm -rf "$W"' EXIT
P=$W/pkg
install -D -m755 "$BIN" "$P/usr/sbin/cygnusd"
for f in compat-check alert tun-setup; do install -D -m755 "$HERE/lib/$f" "$P/usr/lib/cygnus/$f"; done
install -D -m644 "$HERE/aggregator/aggregator.nft" "$P/usr/share/cygnus/aggregator.nft"
for f in cygnusd@.service cygnus-agg@.service cygnus-alert@.service cygnus-compat.service; do
    install -D -m644 "$HERE/systemd/$f" "$P/usr/lib/systemd/system/$f"
done
install -D -m644 "$HERE/sysusers/cygnus.conf" "$P/usr/lib/sysusers.d/cygnus.conf"
install -D -m644 "$HERE/sysctl/60-cygnus.conf" "$P/usr/lib/sysctl.d/60-cygnus.conf"
install -D -m644 "$HERE/apt/90cygnus-compat" "$P/etc/apt/apt.conf.d/90cygnus-compat"
install -d -m750 "$P/etc/cygnus" "$P/etc/cygnus/alert.d"
install -D -m644 "$ROOT/README.md" "$P/usr/share/doc/cygnusd/README.md" 2>/dev/null || true
mkdir -p "$P/DEBIAN"
SIZE=$(du -sk "$P" | cut -f1)
cat > "$P/DEBIAN/control" <<CTL
Package: cygnusd
Version: $VER
Architecture: $ARCH
Maintainer: Cygnus maintainers <root@localhost>
Installed-Size: $SIZE
Section: net
Priority: optional
Recommends: unattended-upgrades, nftables, iproute2
Description: multi-WAN bonding tunnel daemon (duplicate / bond / FEC modes)
 Userspace tunnel that aggregates several WAN links to an aggregator VM,
 with Noise-based encryption, per-link health probing, adaptive reordering
 and Reed-Solomon FEC. Statically linked; no library dependencies.
CTL
echo "/etc/apt/apt.conf.d/90cygnus-compat" > "$P/DEBIAN/conffiles"
cat > "$P/DEBIAN/postinst" <<'SH'
#!/bin/sh
# never fail: a failing postinst would wedge dpkg and stall OS updates
set +e
if [ "$1" = configure ]; then
    systemd-sysusers cygnus.conf >/dev/null 2>&1 || \
        adduser --system --group --no-create-home --home /nonexistent cygnus >/dev/null 2>&1
    chgrp cygnus /etc/cygnus /etc/cygnus/alert.d 2>/dev/null
    mkdir -p /var/lib/cygnus && chown cygnus:cygnus /var/lib/cygnus 2>/dev/null
    sysctl -q -p /usr/lib/sysctl.d/60-cygnus.conf >/dev/null 2>&1
    systemctl enable cygnus-compat.service >/dev/null 2>&1
    if [ -d /run/systemd/system ]; then
        systemctl daemon-reload >/dev/null 2>&1
        # restart running instances onto the new binary
        for u in $(systemctl list-units --plain --no-legend 'cygnusd@*' 'cygnus-agg@*' 2>/dev/null | awk '{print $1}'); do
            # failed instances get another chance (the upgrade may fix them);
            # running ones restart onto the new binary; stopped ones stay stopped
            if systemctl is-failed --quiet "$u"; then
                systemctl reset-failed "$u" >/dev/null 2>&1
                systemctl restart "$u" >/dev/null 2>&1
            else
                systemctl try-restart "$u" >/dev/null 2>&1
            fi
        done
    fi
    /usr/lib/cygnus/compat-check --apt >/dev/null 2>&1
fi
exit 0
SH
cat > "$P/DEBIAN/prerm" <<'SH'
#!/bin/sh
set +e
if [ "$1" = remove ] && [ -d /run/systemd/system ]; then
    for u in $(systemctl list-units --plain --no-legend 'cygnusd@*' 'cygnus-agg@*' 2>/dev/null | awk '{print $1}'); do
        systemctl stop "$u" >/dev/null 2>&1
    done
    systemctl disable cygnus-compat.service >/dev/null 2>&1
fi
exit 0
SH
chmod 755 "$P/DEBIAN/postinst" "$P/DEBIAN/prerm"
mkdir -p "$OUT"
dpkg-deb --root-owner-group -Zxz --build "$P" "$OUT/cygnusd_${VER}_${ARCH}.deb" >/dev/null
echo "$OUT/cygnusd_${VER}_${ARCH}.deb"

# ---------------------------------------------------------------- cygnus-router
# Router integration (no binaries: everything runs via /usr/sbin/cygnusd).
# Depends only on our own cygnusd (unversioned, can never hold back a Debian
# update); Debian packages are Recommends so they can't either.
R=$W/router
install -D -m644 "$HERE/systemd/cygnus-firewall.service" "$R/usr/lib/systemd/system/cygnus-firewall.service"
install -D -m644 "$HERE/systemd/cygnus-netd.service" "$R/usr/lib/systemd/system/cygnus-netd.service"
install -D -m644 "$HERE/sysctl/61-cygnus-router.conf" "$R/usr/lib/sysctl.d/61-cygnus-router.conf"
install -D -m644 "$HERE/apt/52cygnus-unattended" "$R/etc/apt/apt.conf.d/52cygnus-unattended"
install -D -m644 "$HERE/router/router.example.json" "$R/usr/share/cygnus/router.example.json"
install -D -m644 "$HERE/router/wait-online.conf" "$R/usr/lib/systemd/system/systemd-networkd-wait-online.service.d/cygnus.conf"
for f in "$HERE"/cockpit/cygnus/*; do install -D -m644 "$f" "$R/usr/share/cockpit/cygnus/$(basename "$f")"; done
mkdir -p "$R/DEBIAN"
cat > "$R/DEBIAN/control" <<CTL
Package: cygnus-router
Version: $VER
Architecture: all
Maintainer: Cygnus maintainers <root@localhost>
Installed-Size: $(du -sk "$R" | cut -f1)
Section: net
Priority: optional
Depends: cygnusd
Recommends: cockpit-ws, cockpit-system, nftables, conntrack, msmtp, unattended-upgrades, iproute2, ca-certificates
Description: Cygnus multi-WAN router integration (Cockpit page, networkd/nftables rendering)
 Turns a Debian system into the Cygnus router: WAN/LAN/VLAN and tunnel
 configuration from one file (/etc/cygnus/router.json) edited in Cockpit,
 per-WAN routing, fallback load balancing, email alerts, and unattended
 security updates.
CTL
echo "/etc/apt/apt.conf.d/52cygnus-unattended" > "$R/DEBIAN/conffiles"
cat > "$R/DEBIAN/postinst" <<'SH'
#!/bin/sh
set +e
if [ "$1" = configure ]; then
    sysctl -q -p /usr/lib/sysctl.d/61-cygnus-router.conf >/dev/null 2>&1
    mkdir -p /etc/cygnus/keys /etc/cygnus/instances /etc/cygnus/rendered /var/lib/cygnus
    chmod 0750 /etc/cygnus/keys; chgrp cygnus /etc/cygnus/keys /etc/cygnus/instances 2>/dev/null
    # enabling works offline too (image builds / chroots), starting doesn't
    systemctl enable systemd-networkd.service >/dev/null 2>&1
    if [ -d /run/systemd/system ]; then
        systemctl daemon-reload >/dev/null 2>&1
        systemctl start systemd-networkd.service >/dev/null 2>&1
        # re-render with the new version's renderer (keeps the same config)
        if [ -f /etc/cygnus/router.json ]; then
            /usr/sbin/cygnusd router apply /etc/cygnus/router.json --confirm 0 >/dev/null 2>&1 || \
                /usr/lib/cygnus/alert "cygnus-router upgrade: re-applying the configuration failed"
        fi
    fi
fi
exit 0
SH
cat > "$R/DEBIAN/prerm" <<'SH'
#!/bin/sh
set +e
if [ "$1" = remove ] && [ -d /run/systemd/system ]; then
    systemctl disable --now cygnus-netd.service >/dev/null 2>&1
fi
exit 0
SH
chmod 755 "$R/DEBIAN/postinst" "$R/DEBIAN/prerm"
dpkg-deb --root-owner-group -Zxz --build "$R" "$OUT/cygnus-router_${VER}_all.deb" >/dev/null
echo "$OUT/cygnus-router_${VER}_all.deb"
