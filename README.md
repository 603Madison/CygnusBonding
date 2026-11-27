# Cygnus: integrated multi-WAN bonding router

A home router built on Debian 13. It bonds the cable, Starlink and cellular
links into tunnels to an aggregator VM at the colo. All tunneled traffic
leaves there, through one stable public IP.

Each tunnel instance runs one of three modes:

| Mode | Behaviour | Failover |
|---|---|---|
| `duplicate` | every packet on every link; the receiver keeps the first copy | zero gap |
| `bond_failover` | per-packet earliest-delivery striping, with health-probe detection | tens of ms gap |
| `bond_fec` | striping plus Reed-Solomon parity, each share on a different link | zero gap on a single-link loss, while capacity allows |

Instances run side by side, for example the work VLAN on `duplicate` and the
bulk VLAN on `bond_failover`. Policy routing steers each VLAN into its
instance.

**Status:**
- Phase 0 (OS selection, feasibility) is done.
- **Phase 1 (DUPLICATE end-to-end on a booted Debian router + Ubuntu
  aggregator, configured from the Cockpit UI) is complete and awaiting
  review.**
- Next: Phase 2 (BOND_FAILOVER).

| Document | Contents |
|---|---|
| [docs/phase1/REPORT.md](docs/phase1/REPORT.md) | Phase 1 report: what works, evidence, bugs fixed, limits |
| [docs/phase0/REPORT.md](docs/phase0/REPORT.md) | Phase 0 report: results, achievability, open questions |
| [docs/phase0/os-evaluation.md](docs/phase0/os-evaluation.md) | Router OS evaluation and recommendation |
| [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md) | Protocol, modes, link health |
| [docs/SECURITY.md](docs/SECURITY.md) | Threat model, crypto, privileges, vulnerability response |
| [docs/AGGREGATOR.md](docs/AGGREGATOR.md) | Aggregator units, metrics, firewall/NAT |
| [docs/UPDATES.md](docs/UPDATES.md) | How updates are applied and why the package can't block them |
| [lab/README.md](lab/README.md) | Netns test lab and harnesses |
| [CLAUDE.md](CLAUDE.md) | Handoff notes for future Claude Code sessions |
