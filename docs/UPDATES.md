# Updates and update safety

The policy, schedule and support dates are in
[phase0/os-evaluation.md, "Updates on the recommended OS, exactly"](phase0/os-evaluation.md#updates-on-the-recommended-os-exactly).
The test that proves it is `updatetest/run.sh`. Its latest output is in
[phase0/results/update-test.txt](phase0/results/update-test.txt).

## Rules for every package we ship

These are enforced by `packaging/build-deb.sh`, `updatetest/run.sh`, and the
weekly CI run against trixie, forky and sid.

1. **Static binaries and no `Depends:`.** unattended-upgrades holds back any
   update that would remove an installed package. Scenario A of the update
   test demonstrates that a strict dependency in a third-party package
   blocks a Debian security update.
2. **Maintainer scripts never fail.** They run under `set +e` and end with
   `exit 0`. A failing postinst leaves dpkg half-configured and stalls every
   later upgrade.
3. **The dpkg `Post-Invoke` hook (`compat-check --apt`) only reports.** It
   always exits 0. It writes `/var/lib/cygnus/compat.json` and raises an
   alert through `/usr/lib/cygnus/alert`.
4. **Incompatibility fails safe at the service level, not the package
   level.** `ExecStartPre=compat-check --unit` fails, the unit fails, and
   `OnFailure=` raises an alert. Policy routing then applies the instance's
   failure policy (`block` or `direct`; Phase 1).
5. **Kernel changes are checked before they take effect.** compat-check
   inspects the config of every installed kernel, so a kernel without
   `CONFIG_TUN` raises an alert before the nightly reboot activates it.

## Major Debian releases

Debian 13 to 14 is a manual, documented step, needed about once every two
years. The procedure (sources switch, full-upgrade, compat check, rollback
notes) is a Phase 4 deliverable. Because the packages are static, the same
`.deb` installs on both releases; CI verifies this weekly against forky.
