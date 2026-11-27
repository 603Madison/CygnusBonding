#!/bin/bash
# Update-safety test on a real Debian 13 rootfs (debootstrap) with the real
# unattended-upgrades package and real apt/dpkg. Offline and deterministic:
# apt sources point only at local file:// repos whose Release files carry
# the same Origin/Label/Codename as Debian's, so unattended-upgrades'
# stock Debian origin patterns select them exactly as on a live system.
#
#   updatetest/run.sh <trixie-rootfs> <cygnusd.deb> <workdir> [cygnus-router.deb]
#
# Scenarios:
#   A  naive package (Depends: libfoo (= 1.0), like a dynamically linked
#      binary with a strict shlib dependency) + a security update to libfoo
#      -> shows unattended-upgrades HOLDS BACK the security update
#   B  our package (static, no Depends) + the same security update
#      -> security update applied, package untouched
#   C  our package + an OS update that makes it incompatible (a kernel
#      without CONFIG_TUN; then /dev/net/tun missing)
#      -> OS update still completes (apt exit 0), alert raised,
#         `compat-check --unit` fails so the tunnel unit fails safe
set -u
ROOTFS=$1 DEB=$2 WORK=$3 RDEB=${4:-}
HERE=$(cd "$(dirname "$0")" && pwd)
mkdir -p "$WORK"
PASS=0 FAIL=0
ok() { echo "  PASS: $*"; PASS=$((PASS+1)); }
bad() { echo "  FAIL: $*"; FAIL=$((FAIL+1)); }

mkpkg() { # name version outdir [depends] [extra-file-src:dst]
    local n=$1 v=$2 o=$3 dep=${4:-} extra=${5:-} d
    d=$(mktemp -d)
    mkdir -p "$d/DEBIAN" "$d/usr/share/$n"
    echo "$n $v" > "$d/usr/share/$n/version"
    if [[ -n $extra ]]; then mkdir -p "$d/$(dirname "${extra#*:}")"; cp "${extra%%:*}" "$d/${extra#*:}"; fi
    {
        echo "Package: $n"; echo "Version: $v"; echo "Architecture: all"
        echo "Maintainer: test <t@localhost>"; [[ -n $dep ]] && echo "Depends: $dep"
        echo "Description: update-test fixture $n"
    } > "$d/DEBIAN/control"
    dpkg-deb --root-owner-group --build "$d" "$o/${n}_${v}_all.deb" >/dev/null
    rm -rf "$d"
}

mkrepo() { # dir origin label codename suite
    local dir=$1
    (cd "$dir" && dpkg-scanpackages --multiversion . /dev/null > Packages 2>/dev/null && gzip -kf Packages &&
     apt-ftparchive -o APT::FTPArchive::Release::Origin="$2" -o APT::FTPArchive::Release::Label="$3" \
        -o APT::FTPArchive::Release::Codename="$4" -o APT::FTPArchive::Release::Suite="$5" release . > Release)
}

new_root() { # name -> fresh copy of the rootfs with local repos
    local r=$WORK/$1
    rm -rf "$r"; cp -a "$ROOTFS" "$r"
    mkdir -p "$r/repo/main" "$r/repo/security" "$r/repo/cygnus"
    rm -f "$r/etc/apt/sources.list" "$r"/etc/apt/sources.list.d/*
    cat > "$r/etc/apt/sources.list.d/test.list" <<EOF
deb [trusted=yes] file:/repo/main ./
deb [trusted=yes] file:/repo/security ./
deb [trusted=yes] file:/repo/cygnus ./
EOF
    # stock Debian unattended-upgrades config (50unattended-upgrades) is used as shipped
    echo "$r"
}

refresh() { # root
    mkrepo "$1/repo/main" Debian Debian trixie stable
    mkrepo "$1/repo/security" Debian Debian-Security trixie-security stable-security
    mkrepo "$1/repo/cygnus" Cygnus Cygnus trixie stable
    chroot "$1" apt-get update -qq >/dev/null 2>&1
}

uu() { # root -> runs unattended-upgrade like the systemd timer would
    chroot "$1" unattended-upgrade -v > "$1/uu.log" 2>&1
    echo $?
}

installed() { chroot "$1" dpkg-query -W -f='${Version}' "$2" 2>/dev/null; }

FIX=$WORK/fixtures; mkdir -p "$FIX"
mkpkg libfoo 1.0 "$FIX"
mkpkg libfoo 2.0 "$FIX"           # the "security update"
mkpkg cygnus-bad 0.1 "$FIX" "libfoo (= 1.0)"
printf '# fake kernel config\n# CONFIG_TUN is not set\nCONFIG_NF_TABLES=y\n' > "$FIX/config-9.9.9-fake"
mkpkg linux-image-9.9.9-fake 9.9.9 "$FIX" "" "$FIX/config-9.9.9-fake:boot/config-9.9.9-fake"

echo "== Debian release under test: $(cat "$ROOTFS/etc/debian_version"), unattended-upgrades $(chroot "$ROOTFS" dpkg-query -W -f='${Version}' unattended-upgrades)"

echo "== Scenario A: naive packaging (strict library dependency)"
R=$(new_root A)
cp "$FIX/libfoo_1.0_all.deb" "$R/repo/main/"; cp "$FIX/cygnus-bad_0.1_all.deb" "$R/repo/cygnus/"
refresh "$R"
chroot "$R" apt-get install -y -qq cygnus-bad >/dev/null 2>&1
echo "  installed: libfoo $(installed "$R" libfoo), cygnus-bad $(installed "$R" cygnus-bad)"
cp "$FIX/libfoo_2.0_all.deb" "$R/repo/security/"; refresh "$R"
rc=$(uu "$R")
echo "  unattended-upgrade exit=$rc; libfoo now $(installed "$R" libfoo)"
grep -iE "kept back|held|cannot|not upgraded|No packages found|Packages that will be upgraded|blacklist" "$R/uu.log" | sed 's/^/    uu.log: /' | head -5
if [[ $(installed "$R" libfoo) == 1.0 ]]; then
    ok "demonstrated the hazard: security update to libfoo was held back by a third-party package's strict dependency"
else
    bad "expected libfoo security update to be held back"
fi

echo "== Scenario B: our packages (static cygnusd, no Debian Depends)"
R=$(new_root B)
cp "$FIX/libfoo_1.0_all.deb" "$R/repo/main/"; cp "$DEB" "$R/repo/cygnus/"
[[ -n $RDEB ]] && cp "$RDEB" "$R/repo/cygnus/"
refresh "$R"
PKGS="libfoo cygnusd"; [[ -n $RDEB ]] && PKGS="$PKGS cygnus-router"
chroot "$R" apt-get install -y -qq --no-install-recommends $PKGS > "$R/install.log" 2>&1; rc=$?
echo "  apt-get install exit=$rc; cygnusd $(installed "$R" cygnusd), libfoo $(installed "$R" libfoo)"
[[ $rc == 0 ]] && ok "cygnusd installs cleanly" || { bad "install failed"; cat "$R/install.log"; }
[[ -n $(dpkg-deb -f "$DEB" Depends) ]] && bad "package has Depends" || ok "package declares no Depends"
if [[ -n $RDEB ]]; then
    d=$(dpkg-deb -f "$RDEB" Depends)
    [[ $d == "cygnusd" ]] && ok "cygnus-router depends only on our own cygnusd (unversioned): '$d'" || bad "cygnus-router Depends: '$d'"
    [[ -n $(installed "$R" cygnus-router) ]] && ok "cygnus-router installs cleanly" || bad "cygnus-router not installed"
fi
cp "$FIX/libfoo_2.0_all.deb" "$R/repo/security/"; refresh "$R"
rc=$(uu "$R")
echo "  unattended-upgrade exit=$rc; libfoo now $(installed "$R" libfoo), cygnusd $(installed "$R" cygnusd)"
[[ $(installed "$R" libfoo) == 2.0 ]] && ok "security update applied unattended" || bad "security update not applied"
[[ -n $(installed "$R" cygnusd) ]] && ok "cygnusd still installed" || bad "cygnusd was removed"
[[ -n $RDEB ]] && { [[ -n $(installed "$R" cygnus-router) ]] && ok "cygnus-router still installed" || bad "cygnus-router was removed"; }

echo "== Scenario C: OS update makes cygnusd incompatible"
R=$(new_root C)
cp "$DEB" "$R/repo/cygnus/"; refresh "$R"
mkdir -p "$R/dev/net"; mknod "$R/dev/net/tun" c 10 200 2>/dev/null; chmod 666 "$R/dev/net/tun"
chroot "$R" apt-get install -y -qq cygnusd >/dev/null 2>&1
echo "  baseline compat: $(cat "$R/var/lib/cygnus/compat.json" 2>/dev/null)"
grep -q '"ok":true' "$R/var/lib/cygnus/compat.json" 2>/dev/null && ok "compat check passes before the update" || bad "baseline compat not ok"
# a kernel update without tun support arrives through the security channel
cp "$FIX/linux-image-9.9.9-fake_9.9.9_all.deb" "$R/repo/security/"; refresh "$R"
chroot "$R" apt-get install -y -qq linux-image-9.9.9-fake > "$R/kinst.log" 2>&1; rc=$?
echo "  'kernel' update via apt: exit=$rc"
[[ $rc == 0 ]] && ok "OS update completed despite incompatibility (apt exit 0)" || bad "OS update failed"
echo "  compat.json: $(cat "$R/var/lib/cygnus/compat.json" 2>/dev/null)"
echo "  alerts.log:  $(tail -1 "$R/var/lib/cygnus/alerts.log" 2>/dev/null)"
grep -q "9.9.9-fake has no tun" "$R/var/lib/cygnus/alerts.log" 2>/dev/null && ok "alert raised before reboot into the incompatible kernel" || bad "no alert"
# now the incompatibility becomes real (booted kernel lacks tun)
rm -f "$R/dev/net/tun"
chroot "$R" /usr/lib/cygnus/compat-check --unit >/dev/null 2>&1; rc=$?
echo "  compat-check --unit (ExecStartPre) exit=$rc"
[[ $rc == 1 ]] && ok "tunnel unit would fail safe (ExecStartPre fails -> OnFailure alert)" || bad "unit would start anyway"
grep -q "selftest failed" "$R/var/lib/cygnus/alerts.log" && ok "alert raised for failed selftest" || bad "no selftest alert"
chroot "$R" /usr/lib/cygnus/compat-check --apt; rc=$?
[[ $rc == 0 ]] && ok "apt hook mode still exits 0 while incompatible" || bad "apt hook returned $rc"
# further OS updates keep working while the package is broken
mkpkg libfoo 3.0 "$R/repo/security"; refresh "$R"
chroot "$R" apt-get install -y -qq libfoo >/dev/null 2>&1; rc=$?
[[ $rc == 0 && $(installed "$R" libfoo) == 3.0 ]] && ok "later OS updates unaffected while cygnusd is incompatible" || bad "later update failed ($rc)"

echo "== result: $PASS passed, $FAIL failed"
[[ $FAIL == 0 ]]
