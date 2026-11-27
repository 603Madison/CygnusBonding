# Aggregator (colo VM, Ubuntu 24.04)

**Status:** Phase 1. The `cygnusd` .deb installs on Ubuntu 24.04. It has
been verified on a booted Ubuntu 24.04 system (systemd-nspawn) in
`lab/e2e.py`.

## Install and add a tunnel instance

1. Install the package: `sudo apt install ./cygnusd_<version>_amd64.deb`.
   Later this comes from the signed apt repo.
2. On the router, open **Cygnus router → Tunnels** and click **Router key**
   (once), then **Aggregator config**. It shows one command; run it on the
   aggregator:

   ```sh
   sudo cygnusd agg-setup --name work --port 51900 --address 10.99.0.1/30 \
     --client-key <router key> --psk <psk> --mtu 1380 --metrics-port 9610 --routes 192.168.20.0/24
   ```

   It writes `/etc/cygnus/work.toml`, the keys under `/etc/cygnus/keys/`
   (0640 root:cygnus) and `/etc/cygnus/work.net`. It then loads the NAT
   rules and starts `cygnus-agg@work`. The last line it prints is the
   aggregator's public key.
3. Paste that key into the tunnel's **Aggregator public key** field and
   **Apply**.

Re-running `agg-setup` updates the instance in place. On key rotation it
keeps previously accepted client keys unless you pass `--replace-keys`.

## Runtime

- **Service model:** one systemd unit per client instance,
  `cygnus-agg@<name>.service`, running `cygnusd server -c
  /etc/cygnus/<name>.toml`.
- **Why systemd rather than Podman:**
  - The daemon is one static binary with no runtime dependencies, so a
    container adds an image to patch without adding isolation we lack. The
    systemd sandbox already gives zero capabilities, `ProtectSystem=strict`,
    syscall filtering and `DevicePolicy=closed`.
  - The tun device and NAT rules must live in the host's network namespace
    anyway.
  - Ubuntu's unattended-upgrades then covers the whole stack.
- **Health check:** `Type=notify` with `WatchdogSec=10s`. The daemon pings
  the watchdog from its control loop, so a wedged process is killed and
  restarted.
- **Restart policy:** `Restart=always` (2 s delay); `StartLimitBurst=5` per
  300 s, then `OnFailure=cygnus-alert@`.
- **Logs:** journald (`journalctl -u cygnus-agg@work`). Lines carry
  wall-clock and process-relative timestamps.
- **Metrics:**
  - Prometheus text at `http://<metrics_listen>/metrics` and JSON at
    `/status`, per instance on its own localhost port, e.g. `127.0.0.1:9611`.
  - Scrape it locally, or over the management VPN. **Never expose it
    publicly:** it is unauthenticated.
  - Instance series: `cygnus_session_established`,
    `cygnus_tun_{rx,tx}_{packets,bytes}_total`, `cygnus_queue_drops_total`,
    `cygnus_decrypt_failures_total`, `cygnus_replay_drops_total`,
    `cygnus_handshakes_total`, `cygnus_handshake_rejects_total`,
    `cygnus_fec_recovered_total`, `cygnus_reorder_*`.
  - Per-link series: `cygnus_link_up{link=...}`, `cygnus_link_degraded`,
    `cygnus_link_rtt_seconds`, `cygnus_link_loss_ratio`,
    `cygnus_link_{tx,rx}_{bytes,packets}_total`,
    `cygnus_link_transitions_total`.
  - Suggested alerts: `cygnus_session_established == 0` for 1m; `sum by
    (instance) (cygnus_link_up) < 2` for 5m;
    `rate(cygnus_handshake_rejects_total[5m]) > 1`.

## Instance config (written by `agg-setup`)

```toml
# /etc/cygnus/work.toml
name = "work"
listen = "0.0.0.0:51900"            # one UDP port per instance
tun = "cygs-work"
private_key_file = "/etc/cygnus/keys/work-server.key"
client_public_keys = ["<router work instance public key>"]   # 2 entries during rotation
psk_file = "/etc/cygnus/keys/work.psk"
allowed_modes = ["duplicate"]       # optional: pin what the router may request
status_file = "/run/cygnus/work/status.json"
metrics_listen = "127.0.0.1:9611"
```

The mode and FEC parameters are chosen **by the router**, inside the
authenticated handshake, so changing a mode never requires touching the
aggregator. Use `allowed_modes` to restrict it.

The aggregator listens on `0.0.0.0`. It answers each client *from the
address the client sent to* (`IP_PKTINFO`), so VMs with several addresses
work. Without this, the replies would leave from whatever source the
routing table picks and the router would drop them. The e2e lab hit exactly
that, and it is fixed.

## Network: addressing, routing, NAT, firewall

**What the package installs:**
- `/usr/share/cygnus/aggregator.nft`, loaded by every `cygnus-agg@` unit. It
  only *adds* tunnel forwarding, MSS clamping and egress masquerade, and
  never installs a default-drop policy, so it can't lock you out of SSH.
- The tun address and return routes from `<name>.net`, applied by the
  unit's root-only `tun-setup` step.

The hardened input ruleset below is recommended; apply it yourself.

- **Addressing.** Each instance has a /30 transfer net on its tun, e.g.
  `10.99.0.1/30` on the aggregator and `10.99.0.2/30` on the router.
- **Routing.** Return traffic for the router's LAN/VLAN prefixes goes into
  the tun, e.g. `ip route add 10.10.20.0/24 dev cygs-work`.
- **Egress.** All tunneled traffic leaves with the VM's public address,
  which is the stable public IP.

```nft
# /etc/nftables.d/cygnus.nft  (include from /etc/nftables.conf)
table inet cygnus {
  set tunnel_ports { type inet_service; elements = { 51900, 51901, 51902 } }

  chain input {
    type filter hook input priority filter; policy drop;
    ct state established,related accept
    iif "lo" accept
    meta l4proto { icmp, ipv6-icmp } accept
    tcp dport 22 ip saddr <your admin prefix> accept      # SSH from admin only
    udp dport @tunnel_ports accept                        # tunnel (client always initiates)
    # metrics ports are bound to 127.0.0.1: no rule needed
  }

  chain forward {
    type filter hook forward priority filter; policy drop;
    ct state established,related accept
    iifname "cygs-*" oifname "eth0" accept                # tunnel -> internet
    # no inbound forwarding from the internet into tunnels (add DNAT rules explicitly if wanted)
  }

  chain forward_mss {
    type filter hook forward priority mangle;
    tcp flags syn tcp option maxseg size set rt mtu       # MSS clamp (router clamps too)
  }
}

table ip cygnus_nat {
  chain postrouting {
    type nat hook postrouting priority srcnat;
    oifname "eth0" iifname "cygs-*" masquerade            # stable public IP for all tunneled traffic
  }
}
```

### Sysctls

The package installs these as `/usr/lib/sysctl.d/60-cygnus.conf`:

```
net.ipv4.ip_forward = 1
net.core.rmem_max = 16777216
net.core.wmem_max = 16777216
```

### Security notes

- **Exposed surface.** The only exposed service is the UDP tunnel port.
  Junk is rejected by mac1 before any DH, and handshakes are rate-limited.
- **Restricting sources.** If your Starlink/cellular CGNAT ranges are
  stable, you *could* restrict the source addresses on the tunnel ports.
  Usually they are not, so the crypto is the gate.
- **Exposure is per instance.** Each instance has its own key, port and tun.
  A compromise of one instance's key does not expose the others.
