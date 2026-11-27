#!/bin/bash
# Build and run the booted end-to-end environment (run as root).
#
#   lab/e2e-env.sh build <workdir> <debdir>   debootstrap the router (Debian 13) and
#                                              aggregator (Ubuntu 24.04) images and
#                                              install the .debs from <debdir>
#   lab/e2e-env.sh up <workdir>               lab in container mode + boot both + pair them
#   lab/e2e-env.sh upgrade <workdir> <debdir> dpkg -i new .debs inside the running systems
#   lab/e2e-env.sh down                       stop containers, tear down the lab
#
# Then: E2E_ROUTER_ROOT=<workdir>/router-root lab/e2e.py test   (the root enables the reboot check)
#       ip netns exec cy-lan node lab/ui_test.js
# Needs: debootstrap, systemd-container, dnsmasq-base, conntrack, ethtool, nftables,
#        iproute2, python3 (and node + playwright for the UI test).
set -euo pipefail
LAB=$(cd "$(dirname "$0")" && pwd)
ROUTER_PKGS=systemd,systemd-sysv,dbus,iproute2,nftables,cockpit-ws,cockpit-bridge,cockpit-system,unattended-upgrades,msmtp,iputils-ping,procps,ca-certificates,curl,less,sudo,conntrack
AGG_PKGS=systemd,systemd-sysv,dbus,iproute2,nftables,iputils-ping,procps,ca-certificates

init_ids() { # rootfs hostname
    echo "$2" > "$1/etc/hostname"
    : > "$1/etc/machine-id"
    chroot "$1" systemd-machine-id-setup >/dev/null 2>&1 || true
}

install_debs() { # rootfs debs...
    local r=$1; shift
    cp "$@" "$r/var/tmp/"
    local names=()
    for d in "$@"; do names+=("/var/tmp/$(basename "$d")"); done
    chroot "$r" dpkg -i "${names[@]}"
}

case ${1:-} in
build)
    W=$2 D=$3
    mkdir -p "$W"
    # debootstrap's second stage can trip over dependency order with cockpit;
    # finish configuration explicitly afterwards
    debootstrap --variant=minbase --include=$ROUTER_PKGS trixie "$W/router-root" http://deb.debian.org/debian \
        > "$W/router-debootstrap.log" 2>&1 || true
    mount -t proc proc "$W/router-root/proc"
    chroot "$W/router-root" sh -c 'DEBIAN_FRONTEND=noninteractive dpkg --configure -a; DEBIAN_FRONTEND=noninteractive apt-get -f install -y -q' \
        >> "$W/router-debootstrap.log" 2>&1 || true
    umount "$W/router-root/proc"
    chroot "$W/router-root" dpkg-query -W cockpit-ws systemd sudo conntrack >/dev/null
    init_ids "$W/router-root" cygnus
    chroot "$W/router-root" sh -c 'useradd -m -s /bin/bash -G sudo admin 2>/dev/null || true; echo admin:cygnus-lab | chpasswd'
    install_debs "$W/router-root" "$D"/cygnusd_*.deb "$D"/cygnus-router_*.deb
    debootstrap --variant=minbase --include=$AGG_PKGS noble "$W/agg-root" http://archive.ubuntu.com/ubuntu \
        > "$W/agg-debootstrap.log" 2>&1
    init_ids "$W/agg-root" cygagg
    install_debs "$W/agg-root" "$D"/cygnusd_*.deb
    echo "built $W/router-root (Debian 13) and $W/agg-root (Ubuntu 24.04)"
    ;;
up)
    W=$2
    [[ $(stat -c %a /dev/net/tun) == 666 ]] || chmod 666 /dev/net/tun
    "$LAB/lab.sh" down >/dev/null 2>&1 || true
    LAB_ROUTER=container "$LAB/lab.sh" up
    "$LAB/nspawn.sh" boot cygagg "$W/agg-root" cy-agg
    "$LAB/nspawn.sh" boot cygrouter "$W/router-root" cy-rtr
    python3 "$LAB/e2e.py" setup
    ;;
upgrade)
    W=$2 D=$3
    cp "$D"/*.deb "$W/router-root/var/tmp/"; cp "$D"/cygnusd_*.deb "$W/agg-root/var/tmp/"
    "$LAB/nspawn.sh" exec cygrouter sh -c "dpkg -i /var/tmp/$(basename "$D"/cygnusd_*.deb) /var/tmp/$(basename "$D"/cygnus-router_*.deb)"
    "$LAB/nspawn.sh" exec cygagg dpkg -i "/var/tmp/$(basename "$D"/cygnusd_*.deb)"
    ;;
down)
    "$LAB/nspawn.sh" stop cygrouter || true
    "$LAB/nspawn.sh" stop cygagg || true
    "$LAB/lab.sh" down
    ;;
*) sed -n '2,13p' "$0"; exit 2 ;;
esac
