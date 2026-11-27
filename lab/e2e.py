#!/usr/bin/env python3
"""End-to-end test on booted systems (run as root).

Router  = Debian 13 container (systemd, networkd, Cockpit, cygnusd + cygnus-router .debs)
          booted inside the lab's cy-rtr namespace (ports enp1s0..enp4s0).
Aggregator = Ubuntu 24.04 container (cygnusd .deb) booted inside cy-agg.
WAN "ISPs" hand out DHCP leases (dnsmasq in cy-agg); links are impaired by the lab.

  lab/e2e.py setup        pair router and aggregator through the same commands the UI uses
  lab/e2e.py test         run every check; prints PASS/FAIL lines and writes a JSON report

Prerequisites: `LAB_ROUTER=container lab/lab.sh up`, then
  lab/nspawn.sh boot cygagg <ubuntu-rootfs> cy-agg
  lab/nspawn.sh boot cygrouter <debian-rootfs> cy-rtr
with the .debs installed in both rootfs (see docs/phase1/REPORT.md).
"""
import json
import os
import re
import subprocess
import sys
import time

LAB = os.path.dirname(os.path.abspath(__file__))
RUN = os.environ.get("LAB_RUN", "/tmp/cygnus-lab")
RESULTS = []
VLAN = os.environ.get("E2E_VLAN") == "1"
# LAN host address whose traffic is assigned to the tunnel
TUN_SRC = "10.10.20.50" if VLAN else "192.168.1.50"


def sh(cmd, check=True, input=None, timeout=120):
    r = subprocess.run(cmd, shell=isinstance(cmd, str), capture_output=True, text=True, input=input, timeout=timeout)
    if check and r.returncode != 0:
        raise RuntimeError(f"{cmd}: rc={r.returncode} {r.stderr.strip()[-500:]}")
    return r.stdout


def rexec(*a, **kw):
    return sh([os.path.join(LAB, "nspawn.sh"), "exec", "cygrouter"] + list(a), **kw)


def aexec(*a, **kw):
    return sh([os.path.join(LAB, "nspawn.sh"), "exec", "cygagg"] + list(a), **kw)


def ns(n, *a, **kw):
    return sh(["ip", "netns", "exec", n] + list(a), **kw)


def impair(link, *args):
    return sh([os.path.join(LAB, "lab.sh"), "impair", str(link)] + list(args))


def result(name, ok, detail=""):
    RESULTS.append({"check": name, "ok": bool(ok), "detail": detail})
    print(f"{'PASS' if ok else 'FAIL'}: {name}{(' — ' + detail) if detail else ''}", flush=True)


def router_cfg():
    c = json.loads(open(os.path.join(os.path.dirname(LAB), "packaging/router/router.example.json")).read())
    c["tunnels"][0]["aggregator"] = "203.0.113.1:51900"
    # the lab's "internet" is one host; real installs keep 1.1.1.1/9.9.9.9
    for w in c["wans"]:
        w["monitor_targets"] = ["198.18.0.2"]
    # E2E_VLAN=1 (kernels with 802.1Q, e.g. GitHub runners): work VLAN 20 rides
    # the tunnel and the untagged LAN uses plain WAN load balancing. Otherwise
    # (this sandbox has no 802.1Q) the untagged LAN rides the tunnel.
    if not VLAN:
        c["vlans"] = []
        c["lan"]["tunnel"] = "work"
    c["alerts"]["email"] = {"enabled": True, "to": "owner@example.net", "from": "router@example.net",
                            "smtp_host": "198.18.0.2", "smtp_port": 2525, "tls": "none", "username": None}
    return c


def apply(cfg, confirm=0):
    out = rexec("cygnusd", "router", "apply", "-", "--confirm", str(confirm), input=json.dumps(cfg))
    return json.loads(out)


def setup():
    cfg = router_cfg()
    pub = json.loads(rexec("cygnusd", "router", "genkey", "work"))["public_key"]
    print("router public key:", pub)
    apply(cfg)  # placeholder aggregator key for now
    snippet = json.loads(rexec("cygnusd", "router", "agg-snippet", "work"))["snippet"]
    print("aggregator command from the router UI:\n" + snippet)
    cmd = snippet.replace("sudo ", "").replace("\\\n", " ").split()
    out = aexec(*cmd)
    spub = out.strip().splitlines()[-1]
    print("aggregator public key:", spub)
    cfg["tunnels"][0]["server_public_key"] = spub
    print(json.dumps(apply(cfg), indent=1))
    open(os.path.join(RUN, "e2e-router.json"), "w").write(json.dumps(cfg, indent=1))


# ------------------------------------------------------------------ helpers
def lan_setup():
    """cy-lan: hosts on the router's LAN (and work VLAN 20 in VLAN mode)."""
    sh("ip netns exec cy-lan ip addr flush dev l0", check=False)
    ns("cy-lan", "ip", "addr", "add", "192.168.1.50/24", "dev", "l0")
    sh("ip netns exec cy-lan ip route replace default via 192.168.1.1")
    if VLAN:
        sh("ip netns exec cy-lan ip link add link l0 name l0.20 type vlan id 20", check=False)
        ns("cy-lan", "ip", "link", "set", "l0.20", "up")
        sh("ip netns exec cy-lan ip addr replace 10.10.20.50/24 dev l0.20")
        sh("ip netns exec cy-lan ip rule add from 10.10.20.50 lookup 20", check=False)
        sh("ip netns exec cy-lan ip route replace default via 10.10.20.1 table 20")
        sh("ip netns exec cy-lan ip route replace 10.10.20.0/24 dev l0.20 table 20")


WHOAMI = r'''
import socket
s = socket.socket(socket.AF_INET, socket.SOCK_DGRAM); s.bind(("0.0.0.0", 9999))
while True:
    d, a = s.recvfrom(2048); s.sendto(a[0].encode(), a)
'''
SMTP_SINK = r'''
import socketserver, sys, time
class H(socketserver.StreamRequestHandler):
    def handle(self):
        w = lambda s: self.wfile.write((s + "\r\n").encode())
        w("220 sink"); data = False; msg = []
        for raw in self.rfile:
            line = raw.decode(errors="replace").rstrip("\r\n")
            if data:
                if line == ".":
                    data = False; open(sys.argv[1], "a").write("=== %s\n%s\n" % (time.ctime(), "\n".join(msg))); msg = []; w("250 ok")
                else: msg.append(line)
                continue
            u = line.upper()
            if u.startswith(("EHLO", "HELO")): w("250 sink")
            elif u.startswith("DATA"): data = True; w("354 go")
            elif u.startswith("QUIT"): w("221 bye"); return
            else: w("250 ok")
class S(socketserver.ThreadingTCPServer): allow_reuse_address = True
S(("198.18.0.2", 2525), H).serve_forever()
'''


def start_helpers():
    sh("pkill -f cygnus-whoami", check=False)
    sh("pkill -f cygnus-smtpsink", check=False)
    open("/tmp/cygnus-whoami.py", "w").write(WHOAMI)
    open("/tmp/cygnus-smtpsink.py", "w").write(SMTP_SINK)
    subprocess.Popen(["ip", "netns", "exec", "cy-inet", "python3", "/tmp/cygnus-whoami.py", "cygnus-whoami"])
    subprocess.Popen(["ip", "netns", "exec", "cy-inet", "python3", "/tmp/cygnus-smtpsink.py", f"{RUN}/mail.txt", "cygnus-smtpsink"])
    time.sleep(0.5)


def whoami(src, n=1, sport0=40000):
    """Send n UDP flows (distinct source ports) from src; return the source addresses the internet saw."""
    code = f'''
import socket, sys
out = []
for i in range({n}):
    s = socket.socket(socket.AF_INET, socket.SOCK_DGRAM); s.settimeout(1.0)
    s.bind(("{src}", {sport0} + i))
    try:
        s.sendto(b"x", ("198.18.0.2", 9999)); out.append(s.recv(100).decode())
    except Exception: out.append("timeout")
    s.close()
print(" ".join(out))
'''
    return ns("cy-lan", "python3", "-c", code).split()


PATH_NAMES = {"198.18.0.1": "tunnel", "172.16.0": "fiber", "172.16.1": "starlink", "172.16.2": "cellular"}


def path_of(addr):
    for k, v in PATH_NAMES.items():
        if addr.startswith(k):
            return v
    return addr


def ping_gaps(src, interval, count, during=None, at=2.0):
    p = subprocess.Popen(["ip", "netns", "exec", "cy-lan", "ping", "-D", "-n", "-I", src, "-i", str(interval),
                          "-c", str(count), "-W", "1", "198.18.0.2"], stdout=subprocess.PIPE, text=True)
    if during:
        time.sleep(at)
        during()
    out, _ = p.communicate()
    seqs = {int(m.group(2)): float(m.group(1)) for m in re.finditer(r"\[(\d+\.\d+)\].*?icmp_seq=(\d+)", out)}
    lost = count - len(seqs)
    run = best = 0
    for s in range(1, count + 1):
        run = run + 1 if s not in seqs else 0
        best = max(best, run)
    return lost, best * interval * 1000


def wait_for(cond, timeout=30, step=0.5):
    t0 = time.time()
    while time.time() - t0 < timeout:
        try:
            if cond():
                return time.time() - t0
        except Exception:
            pass
        time.sleep(step)
    return None


def rstatus():
    return json.loads(rexec("cygnusd", "router", "status"))


# -------------------------------------------------------------------- tests
def test():
    sh([os.path.join(LAB, "lab.sh"), "profile", "user"])
    lan_setup()
    start_helpers()

    # 1. booted system health
    failed = rexec("systemctl", "--failed", "--no-legend").strip()
    result("router: no failed systemd units", failed == "", failed)
    for u in ["systemd-networkd", "cygnus-firewall", "cygnus-netd", "cygnusd@work", "cockpit.socket", "apt-daily-upgrade.timer"]:
        st = rexec("systemctl", "is-active", u, check=False).strip()
        result(f"router: {u} active", st == "active", st)
    st = aexec("systemctl", "is-active", "cygnus-agg@work", check=False).strip()
    result("aggregator: cygnus-agg@work active", st == "active", st)
    def leases():
        out = rexec("networkctl", "status", "enp1s0", "enp2s0", "enp3s0", check=False)
        return sorted({a for a in re.findall(r"Address: (172\.16\.\d\.\d+)", out)})
    t = wait_for(lambda: len({a.rsplit('.', 1)[0] for a in leases()}) == 3, 30)
    result("router: DHCP leases on all three WANs", t is not None, " ".join(leases()))
    caps = rexec("sh", "-c", "grep CapEff /proc/$(systemctl show -p MainPID --value cygnusd@work)/status").split()[-1]
    user = rexec("sh", "-c", "ps -o user= -p $(systemctl show -p MainPID --value cygnusd@work)").strip()
    result("router: cygnusd@work runs as cygnus with no capabilities", caps == "0000000000000000" and user == "cygnus", f"user={user} CapEff={caps}")
    sec = rexec("systemd-analyze", "security", "cygnusd@work.service", "--no-pager", check=False)
    m = re.search(r"Overall exposure level for \S+: ([\d.]+) (\w+)", sec)
    result("router: systemd-analyze security exposure <= 2.5 (OK)", m and float(m.group(1)) <= 2.5, m.group(0) if m else sec[-200:])
    open(os.path.join(RUN, "e2e-security.txt"), "w").write(sec)

    # 2. path selection: VLAN 20 -> tunnel, untagged LAN -> WAN load balancing
    ok = wait_for(lambda: whoami(TUN_SRC)[0] == "198.18.0.1", 30)
    p = whoami(TUN_SRC, 5)
    result("LAN traffic exits at the aggregator (tunnel, DUPLICATE)", all(x == "198.18.0.1" for x in p), " ".join(map(path_of, p)))
    if VLAN:
        p = whoami("192.168.1.50", 60, 46000)
        dist = {k: sum(path_of(x) == k for x in p) for k in ("fiber", "starlink", "cellular", "tunnel", "timeout")}
        result("VLAN mode: untagged LAN uses WAN load balancing while the work VLAN is tunneled",
               dist["tunnel"] == 0 and dist["timeout"] == 0 and dist["fiber"] > dist["starlink"] > 0, str(dist))

    # 3. DUPLICATE failover through the full product (hard cut of fiber)
    for iv in (0.01, 0.02, 0.05):
        cnt = int(6 / iv)
        lost, burst = ping_gaps(TUN_SRC, iv, cnt, lambda: impair(0, "down"))
        impair(0, "up")
        time.sleep(3)
        result(f"DUPLICATE: fiber hard cut, {int(iv*1000)} ms pings -> no loss", lost == 0, f"lost {lost}/{cnt}, longest gap {burst:.0f} ms")
    lost, burst = ping_gaps(TUN_SRC, 0.02, 300, lambda: impair(0, "loss=30"))
    impair(0, "loss=0")
    result("DUPLICATE: 30% loss on fiber -> no loss", lost == 0, f"lost {lost}/300")

    # 3b. WAN renumbering, as an ISP does it (CGNAT/DHCP address change): the
    #     DHCP server hands the fiber port a different address; networkd
    #     applies it; the tunnel link must rebind and recover by itself.
    old_ip = json.loads(rexec("ip", "-j", "-4", "addr", "show", "dev", "enp1s0"))[0]["addr_info"][0]["local"]
    mac = json.loads(rexec("ip", "-j", "link", "show", "dev", "enp1s0"))[0]["address"]
    new_ip = "172.16.0.222" if old_ip != "172.16.0.222" else "172.16.0.223"
    try:
        os.remove(f"{RUN}/dnsmasq.leases")
    except OSError:
        pass
    sh([os.path.join(LAB, "lab.sh"), "dhcp", f"--dhcp-host={mac},{new_ip}"])
    rexec("networkctl", "reconfigure", "enp1s0")
    def fiber_renumbered_and_up():
        ips = [a["local"] for a in json.loads(rexec("ip", "-j", "-4", "addr", "show", "dev", "enp1s0"))[0]["addr_info"]]
        j = rstatus()["tunnels"]["work"]["status"]
        fiber = [l for l in j["links"] if l["name"] == "fiber"][0]
        jr = rexec("journalctl", "-u", "cygnusd@work", "--no-pager", "-n", "80", check=False)
        # alive again: "up", or "degraded" while flap-damping probation runs
        # (earlier tests in this suite flap fiber on purpose)
        return ips == [new_ip] and "rebinding" in jr and fiber["state"] in ("up", "degraded")
    t = wait_for(fiber_renumbered_and_up, 40)
    result("WAN address change via DHCP: tunnel link rebinds to the new address and recovers",
           t is not None, f"{old_ip} -> {new_ip}, fiber link alive again after {t:.1f} s" if t else "no recovery")

    # 4. tunnel down -> conventional WAN load balancing (owner's requirement)
    def kill_agg():
        aexec("systemctl", "stop", "cygnus-agg@work")
    lost, burst = ping_gaps(TUN_SRC, 0.05, 160, kill_agg, at=2.0)
    result("tunnel down: in-flight ping flow survives the switch (conntrack re-NAT)", lost < 40, f"lost {lost}/160, longest gap {burst:.0f} ms")
    car = rstatus()["tunnels"]["work"]["status"]["tunnel_usable"]
    result("router status shows tunnel down", car is False)
    p = whoami(TUN_SRC, 60, 41000)
    dist = {k: sum(path_of(x) == k for x in p) for k in ("fiber", "starlink", "cellular", "tunnel", "timeout")}
    result("tunnel down: flows load-balanced over the WANs by weight (5:1:3)",
           dist["tunnel"] == 0 and dist["timeout"] == 0 and dist["fiber"] > dist["cellular"] > dist["starlink"] > 0, str(dist))

    # 5. WAN health while in fallback: fiber dies -> netd stops using it (~3 s)
    impair(0, "down")
    t = wait_for(lambda: not [w for w in rstatus()["netd"]["wans"] if w["name"] == "fiber"][0]["healthy"], 15)
    p = whoami(TUN_SRC, 40, 43000)
    dist = {k: sum(path_of(x) == k for x in p) for k in ("fiber", "starlink", "cellular", "timeout")}
    result("WAN failure: netd marks fiber down and new flows avoid it", t is not None and dist["fiber"] == 0 and dist["timeout"] == 0,
           f"detected after {t:.1f} s, flows {dist}" if t else "not detected")
    # 6. email alert for a WAN down > 30 s
    mail0 = open(f"{RUN}/mail.txt").read() if os.path.exists(f"{RUN}/mail.txt") else ""
    got = wait_for(lambda: "WAN fiber" in open(f"{RUN}/mail.txt").read()[len(mail0):], 60, 1)
    result("email alert sent for WAN down > 30 s", got is not None)
    impair(0, "up")
    wait_for(lambda: [w for w in rstatus()["netd"]["wans"] if w["name"] == "fiber"][0]["healthy"], 20)
    aexec("systemctl", "start", "cygnus-agg@work")
    t_up = wait_for(lambda: whoami(TUN_SRC, 1, 42000)[0] == "198.18.0.1", 30)
    result("tunnel back: new flows use the tunnel again", t_up is not None, f"after {t_up:.1f} s" if t_up else "never")

    # 7. test email from the UI action
    r = json.loads(rexec("cygnusd", "router", "test-alert"))
    result("test email (UI button) delivered", r["ok"] and "test alert" in open(f"{RUN}/mail.txt").read(), r.get("output", ""))

    # 8. watchdog: a hung daemon is killed and restarted by systemd
    pid = rexec("systemctl", "show", "-p", "MainPID", "--value", "cygnusd@work").strip()
    rexec("kill", "-STOP", pid)
    t = wait_for(lambda: rexec("systemctl", "show", "-p", "MainPID", "--value", "cygnusd@work").strip() not in (pid, "0"), 40, 1)
    jr = rexec("journalctl", "-u", "cygnusd@work", "--no-pager", "-n", "40", check=False)
    result("watchdog restarts a hung cygnusd", t is not None and "watchdog" in jr.lower(), f"restarted after {t:.0f} s" if t else "no restart")
    wait_for(lambda: whoami(TUN_SRC, 1, 44000)[0] == "198.18.0.1", 30)

    # 9. failing unit -> OnFailure alert email
    mail0 = open(f"{RUN}/mail.txt").read()
    rexec("sh", "-c", "mv /etc/cygnus/keys/work.key /etc/cygnus/keys/work.key.bak && systemctl restart cygnusd@work", check=False)
    got = wait_for(lambda: "cygnusd@work" in open(f"{RUN}/mail.txt").read()[len(mail0):], 60, 1)
    result("unit failure (start limit hit) raises an email alert (OnFailure)", got is not None)
    rexec("sh", "-c", "mv /etc/cygnus/keys/work.key.bak /etc/cygnus/keys/work.key && systemctl reset-failed cygnusd@work && systemctl start cygnusd@work")
    wait_for(lambda: whoami(TUN_SRC, 1, 45000)[0] == "198.18.0.1", 30)

    # 10. apply with confirm: not confirmed -> automatic rollback
    cfg = json.loads(rexec("cygnusd", "router", "show"))
    bad = json.loads(json.dumps(cfg))
    bad["hostname"] = "unconfirmed"
    apply(bad, confirm=15)
    pending = rstatus()["pending_confirm_s"]
    t = wait_for(lambda: json.loads(rexec("cygnusd", "router", "show"))["hostname"] == cfg["hostname"], 40, 1)
    result("unconfirmed change is rolled back automatically", pending is not None and t is not None, f"pending {pending}s, rolled back after {t:.0f} s" if t else "no rollback")

    # 11. firewall: management from the LAN only, nothing reachable from the WAN side
    lan_ok = ns("cy-lan", "sh", "-c", "timeout 3 bash -c '</dev/tcp/192.168.1.1/9090' && echo open || echo closed", check=False).strip()
    lease = re.findall(r"172\.16\.0\.\d+", rexec("networkctl", "status", "enp1s0", check=False))[0]
    wan_ok = ns("cy-agg", "sh", "-c", f"timeout 3 bash -c '</dev/tcp/{lease}/9090' && echo open || echo closed", check=False).strip()
    ssh_wan = ns("cy-agg", "sh", "-c", f"timeout 3 bash -c '</dev/tcp/{lease}/22' && echo open || echo closed", check=False).strip()
    result("firewall: Cockpit reachable from the LAN, nothing from the WAN side", lan_ok == "open" and wan_ok == "closed" and ssh_wan == "closed",
           f"lan:9090={lan_ok} wan:9090={wan_ok} wan:22={ssh_wan}")
    if VLAN:
        vl = ns("cy-lan", "sh", "-c", "timeout 3 bash -c '</dev/tcp/10.10.20.1/9090' && echo open || echo closed", check=False).strip()
        result("firewall: no management from the work VLAN", vl == "closed", f"vlan:9090={vl}")

    # 12. reboot: everything must come back by itself, quickly
    root = os.environ.get("E2E_ROUTER_ROOT")
    if root:
        sh([os.path.join(LAB, "nspawn.sh"), "stop", "cygrouter"])
        t0 = time.time()
        sh([os.path.join(LAB, "nspawn.sh"), "boot", "cygrouter", root, "cy-rtr"], timeout=200)
        booted = time.time() - t0
        ip_sysctls = sh(f"ip netns exec cy-rtr sysctl -q -e -p {os.path.dirname(LAB)}/packaging/sysctl/61-cygnus-router.conf", check=False)
        t = wait_for(lambda: whoami(TUN_SRC, 1, 47000)[0] == "198.18.0.1", 60)
        result("router reboot: boot completes quickly and the tunnel carries traffic again by itself",
               booted < 30 and t is not None, f"boot {booted:.1f} s, tunnel traffic {t:.1f} s after boot" if t else f"boot {booted:.1f} s, no tunnel traffic")
    else:
        print("(skipping reboot check: set E2E_ROUTER_ROOT)")

    json.dump(RESULTS, open(os.path.join(RUN, "e2e-results.json"), "w"), indent=1)
    n = sum(r["ok"] for r in RESULTS)
    print(f"== {n}/{len(RESULTS)} checks passed")
    return n == len(RESULTS)


if __name__ == "__main__":
    if os.geteuid() != 0:
        sys.exit("run as root")
    ok = {"setup": setup, "test": test}[sys.argv[1]]()
    sys.exit(0 if ok in (None, True) else 1)
