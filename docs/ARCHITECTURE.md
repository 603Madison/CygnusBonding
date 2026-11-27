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

## Integration on the router (target design; Phase 1 implements it)

- **Config store.** `/etc/cygnus/router.toml` is the single source of truth.
  It holds WAN links, LAN/VLANs, tunnel instances and policy routes.
- **Rendering.** `cygnus-render` generates:
  - systemd-networkd `.netdev`/`.network` files (WAN DHCP with
    `RouteTable=` per WAN, `RoutingPolicyRule` oif/from per WAN, tun
    addresses, VLAN → tunnel rules);
  - nftables (firewall, NAT, MSS clamp);
  - `/etc/cygnus/<instance>.toml` for each daemon.

  It applies with validation and a confirm-or-rollback timer.
- **UI.** The Cockpit package `cygnus` (HTML/JS, using only the documented
  `cockpit.spawn` / `cockpit.file` / `cockpit.dbus` APIs) shows:
  - per-instance and per-link live stats, from `/run/cygnus/<i>/status.json`;
  - forms that edit `router.toml`;
  - backup and restore;
  - alerts;
  - update and compat status.
- **Service control.** Per-instance systemd units: start, stop and restart
  from the UI, logs from the journal.
