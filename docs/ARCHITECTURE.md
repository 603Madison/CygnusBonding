# Architecture

```
 LAN/VLANs ──► router (Debian 13)                                   aggregator (Ubuntu 24.04, colo)
               policy routing: VLAN ─► cygN (tun)                    cygsN (tun) ─► nft masquerade ─► internet
               cygnusd client (instance N, uid cygnus, 0 caps)        cygnusd server (instance N)
                 ├─ wan0 socket (SO_BINDTODEVICE) ──cable────┐
                 ├─ wan1 socket ───────────────────Starlink───┼──► UDP :519xx (one socket per instance)
                 └─ wan2 socket ───────────────────cellular───┘
```

- **One process per tunnel instance** on each end, as systemd template units
  `cygnusd@NAME` (router) and `cygnus-agg@NAME` (aggregator). Instances are
  fully independent: keys, ports, tun devices and modes.
- **The client always initiates.** That's required because Starlink and
  cellular sit behind CGNAT. The server learns each link's current public
  address from authenticated probes, like WireGuard roaming but per link.

## Data path (`daemon/src/engine.rs`)

The daemon runs these threads:

| Thread | Work |
|---|---|
| tun reader | read IP packet → mode scheduler → encrypt **once** → send on the chosen link(s) |
| rx (client: one per link socket; server: one) | parse → handshake, or replay pre-check → decrypt → probes answered inline; data and parity go to the delivery thread |
| delivery | FEC reconstruction → reorder buffer / dedup → tun write |
| timer (1 ms) | probes, link state machine, handshake and rekey, FEC flush, status file, systemd watchdog |
| metrics | Prometheus text at `/metrics` and JSON at `/status` on a local TCP port |

## Wire format (`daemon/src/wire.rs`)

There are three outer types:

| Type | Purpose |
|---|---|
| INIT | Noise msg 1 + mac1 |
| RESP | Noise msg 2 + mac1 |
| DATA | receiver index + 64-bit counter + AEAD |

- **Inner header.** The 24-byte inner header is inside the AEAD. It carries:
  - kind (DATA, PROBE, PROBE_REPLY, PARITY, KEEPALIVE);
  - the link id;
  - the FEC k/m/index;
  - a 64-bit data sequence number;
  - a 32-bit sender timestamp in µs.
- **Overhead.** Overhead is 56 bytes plus outer IP/UDP: 84 bytes for IPv4,
  104 for IPv6.
- **MTU and MSS.** The default tun MTU is 1380, which fits a 1500-byte path
  with IPv6 outer headers and FEC's 2-byte length prefix. The router clamps
  TCP MSS to the route MTU with nftables. PMTU discovery for links with
  smaller MTUs (some cellular networks) is Phase 2.

## Link health (`daemon/src/link.rs`)

- **Probing.**
  - Every link is probed every `probe.interval_ms` (default 20 ms; about
    50 pps × 3 links × ~90 B ≈ 108 kbit/s of overhead).
  - The server echoes each probe on the same link.
  - Each probe carries the client's view of the link (state, RTT, loss,
    role, configured downstream rate), so both ends schedule from the same
    picture.
- **Measurements.**
  - SRTT and RTTVAR as in TCP.
  - Windowed minimum RTT (the baseline).
  - Loss over the last `window` probes.
- **States.**

  | State | Rule |
  |---|---|
  | DOWN | no reply for `max(dead_misses × interval, srtt + 4·rttvar + interval)` (default ≈ 80–100 ms) |
  | DEGRADED | loss > `loss_degraded_pct` (10%), or SRTT > baseline + `latency_degraded_ms` (150 ms), or **probation** |
  | UP | otherwise |

  - **Probation:** after recovering from DOWN, a link stays DEGRADED for
    2 s, doubling per repeated flap up to 64 s. This is flap damping.
  - **Recovery** needs `up_probes` (5) consecutive replies.
- **Server side.** A link is DOWN when no probe has arrived within the same
  budget, otherwise it takes the client-reported state.

## Modes (`handle_tun_packet` in engine.rs)

| Mode | Upstream / downstream behaviour | Reorder buffer |
|---|---|---|
| `duplicate` | One ciphertext is sent on every non-DOWN link. A slow link whose virtual queue is past `max_queue_ms` skips its copy, so a 500 kbit/s link can't build a queue. The receiver keeps the first copy. Dedup is the AEAD replay window. | off (deliver on first arrival) |
| `bond_failover` | Per packet: the earliest-delivery link among the best tier (active UP → active DEGRADED → standby → anything). Estimated delivery = virtual-queue delay at the link's configured rate + SRTT/2. Packets that would queue past `max_queue_ms` are dropped at ingress, which gives TCP a clean congestion signal instead of a bloated modem buffer. | on |
| `bond_fec` | Systematic Reed-Solomon (GF(2^8)) with k data + m parity shares, each share on a different link. Links are ordered by estimated delivery: data first, parity on the next links. Data is never delayed. A group closes when it is full or after `fec.flush_ms` (2 ms), shortened to the k' packets it has (k'=1 is duplication, good for sparse traffic). With fewer links than k+m, it drops to k' = links − m, then to plain bonding. | on (timeout only, + flush time) |

**Adaptive reorder buffer** (`daemon/src/reorder.rs`). It holds
out-of-order packets until one of these happens:
- the gap fills;
- the timeout passes. The timeout is the spread of one-way delays across
  the links currently carrying data, plus 3× deviation, clamped to
  `[min_ms, max_ms]`. One-way delays come from sender timestamps; the
  unknown clock offset cancels out in the differences.
- (non-FEC only) every active link has delivered a later sequence number.
  Links are FIFO, so the missing packet is lost.

Late packets are delivered rather than dropped.

## Crypto, privileges, threat model

See [SECURITY.md](SECURITY.md).

## Integration on the router (implemented in Phase 1)

### One config file, everything else generated

`/etc/cygnus/router.json` is the single source of truth. It holds:
- WANs: interface, DHCP or static, rates, role, probe interval, health targets;
- the LAN and VLANs: addresses, DHCP pools, which tunnel carries each one,
  management access;
- tunnels: mode, aggregator, keys and WANs used;
- email alerts and the update reboot window.

Keys live in `/etc/cygnus/keys/` (never in the JSON). The Cockpit page
edits the JSON. `cygnusd router apply` (run as root through Cockpit's
superuser channel) does the rest, in this order:

1. **Validate.** Every error message is shown in the UI.
2. **Render** (`daemon/src/router.rs`):
   - systemd-networkd files: WAN DHCP clients with a per-WAN routing table,
     LAN/VLANs with networkd's DHCP server, and tun devices owned by user
     `cygnus` with `IgnoreCarrierLoss`;
   - all policy rules;
   - the nftables ruleset;
   - cygnusd instance configs;
   - the netd config, msmtp config and apt reboot window.
3. **Install atomically**, removing stale generated files.
4. **Activate.** Reload networkd, reload the firewall, (re)start netd and
   the tunnel instances (`reset-failed` first, so deliberate restarts never
   count as a crash loop).
5. **Confirm or roll back.** Unless confirmed within 120 s, a
   `systemd-run` timer restores the previous config and raises an alert.

Package upgrades re-render the same config with the new renderer.

### Routing: tunnel when usable, otherwise conventional WAN load balancing

Policy rules, in priority order:

| Prio | Rule | Purpose |
|---|---|---|
| 90 | `lookup main suppress_prefixlength 0` | connected / LAN routes always win (main has no default route) |
| 100 | `oif <wan i> → table 100+i` | cygnusd's per-WAN sockets (SO_BINDTODEVICE) and netd's health pings |
| 150 | `fwmark 0x100+i → table 100+i` | a flow that left through WAN i stays there (sticky, from conntrack mark) |
| 200 | `from <network> → table 200+t` | networks assigned to tunnel t (`default dev cyg-t`) |
| 300 | `fwmark 0x10+i → table 100+i` | per-flow WAN choice (nftables `jhash` over `@lb_slots`) |
| 310+ | `fwmark 0x10+i → other WAN tables` | spill-over when WAN i has no route |
| 320 / 330+ | `iif lo → table 99`, then each WAN | the router's own traffic (netd keeps table 99 on the best healthy WAN) |

How the tunnel-down fallback works:

- **The daemon signals it.** When cygnusd has no usable tunnel (no session,
  nothing authenticated for 600 ms, or every link DOWN), it turns its tun
  **carrier off** with `TUNSETCARRIER`, which needs no privilege. This is
  the only signal it gives.
- **The kernel reroutes.** With `ignore_routes_with_linkdown=1`, rule 200's
  route is skipped and lookup falls through to the load-balancing rules.
- **Replies must validate.** `src_valid_mark=1` is required so that reverse
  path checks honour the marks; without it, replies to load-balanced flows
  are dropped.
- **netd fixes in-flight flows.** It sees the tun's operstate change (via
  netlink, after the kernel's linkwatch has really rerouted). It then:
  - on tunnel down, deletes that network's conntrack entries, so in-flight
    flows are re-NATed out a WAN;
  - on tunnel up, deletes UDP/ICMP entries pinned to a WAN, so calls move
    back into the tunnel. TCP stays on its WAN until it ends.
- **Measured** (booted e2e): an in-flight ping lost 5/160 packets (a 250 ms
  gap); new flows used the WANs in a 5:1:3 ratio; the tunnel took new flows
  back about 3 s after the aggregator returned.

### netd (`cygnusd netd`, `cygnus-netd.service`)

- Runs as root uid, but with only `CAP_NET_ADMIN`/`CAP_NET_RAW` and a
  sandbox.
- Pings each WAN's health targets through that WAN once per second. A WAN
  is down after 3 s of silence and up again after 2 good rounds.
- Rewrites `@lb_slots`: 20 slots weighted by configured download rate,
  active WANs only (standby WANs are used only if no active one is healthy).
- Maintains table 99 for the router's own traffic.
- Flushes conntrack on tunnel transitions, as described above.
- Sends email alerts for a WAN or tunnel down for 30 s, and for recovery.

### Alerts

`/usr/lib/cygnus/alert` sends each alert to four places:
- the journal, at priority crit;
- the UI's alert log;
- email via msmtp, configured on the Cygnus page (SMTP password kept 0600
  root in `/etc/cygnus/keys/smtp-password`);
- hooks in `/etc/cygnus/alert.d/`.

Alerts come from:
- `OnFailure=` of every cygnus unit;
- the compat check after OS updates;
- netd;
- unconfirmed-change rollback.

### Aggregator pairing

1. The router UI's **Aggregator config** button prints one command.
2. Run it on the aggregator: `sudo cygnusd agg-setup --name … --client-key …
   --psk …`. It writes the instance config, keys, return routes and NAT
   rules, starts `cygnus-agg@<name>`, and prints the aggregator's public
   key.
3. Paste that key into the tunnel's settings in the UI.

The aggregator replies *from the address the client sent to*
(`IP_PKTINFO`), so multi-addressed VMs work.
