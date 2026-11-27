#!/bin/sh
# Build cygnusd_<version>_<arch>.deb from a static binary.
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
for f in "$HERE"/systemd/*; do install -D -m644 "$f" "$P/usr/lib/systemd/system/$(basename "$f")"; done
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
    if [ -d /run/systemd/system ]; then
        systemctl daemon-reload >/dev/null 2>&1
        systemctl enable cygnus-compat.service >/dev/null 2>&1
        # restart running instances onto the new binary
        for u in $(systemctl list-units --plain --no-legend 'cygnusd@*' 'cygnus-agg@*' 2>/dev/null | awk '{print $1}'); do
            systemctl try-restart "$u" >/dev/null 2>&1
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
