# Security: threat model, design, vulnerability response

## Assets

1. **Confidentiality and integrity of tunneled traffic.** The work VLAN goes
   over third-party networks: cable ISP, Starlink, cellular, colo transit.
2. **Router and aggregator hosts.** The daemon is network-facing on both.
3. **Availability:** zero-gap or fast failover is the point of the product.
4. **Long-term keys:** the client and server static keys, and the PSK.

## Adversaries and what we defend against

| Adversary | Capability | Defense |
|---|---|---|
| Passive on-path (ISP, CGNAT, transit) | read all packets on one or more WANs | Noise IKpsk2 (X25519, ChaCha20-Poly1305, BLAKE2s): forward secrecy, payload and inner headers encrypted. Only outer type, receiver index, counter and size/timing are visible. |
| Active on-path | inject, modify, replay, drop | AEAD on every data packet. A 64k-entry replay window keyed by AEAD counter, checked before decryption. Handshake msg-1 timestamp must strictly increase per client. mac1 on handshake messages. |
| Off-path internet scanner/attacker | send arbitrary UDP to the aggregator port | mac1 (keyed by the server's public key): junk is dropped before any DH. Handshake token bucket (50/s, burst 20). Unknown client static keys rejected. All parsers bounds-checked and fuzzed. |
| Quantum adversary recording traffic now | break X25519 later | optional 32-byte PSK mixed into the handshake (`psk_file`), as in WireGuard. |
| Compromised daemon (RCE via a bug) | runs as the daemon | Least privilege: dedicated user, **zero capabilities**, systemd sandbox (see below). Worst case: read/modify tunneled plaintext and the instance key. It cannot reconfigure the host. |
| Compromised aggregator VM | full control of the far end | Out of scope for confidentiality (it terminates the tunnel by design). Mitigation: per-instance keys; revoke by removing the client key on the server or rotating on the router. |
| Malicious authenticated peer | sends well-formed but hostile inner packets | Bounded state everywhere: FEC groups capped (4096), reorder buffer capped (16384), parser limits. The receive-path fuzz target covers this. |

### What is out of scope or not defended

- **Traffic analysis.** Packet sizes and timing are visible. There is no
  padding or cover traffic.
- **DoS by an on-path attacker** who simply drops packets. Multi-WAN helps:
  they must sit on every path.
- **Endpoint redirection by an on-path attacker.** An attacker who forwards a
  fresh authentic probe from another address can redirect the server's
  downstream for that link. This is the same property WireGuard roaming
  has: it is equivalent to dropping, not a confidentiality break.
- **Cookie (mac2) under-load mechanism.** Not implemented yet. We rely on
  mac1 plus a token bucket. Phase 4 TODO.

## Crypto: no custom cryptography

- **Handshake:** `Noise_IKpsk2_25519_ChaChaPoly_BLAKE2s`, the exact pattern
  WireGuard uses, via the `snow` crate. The prologue binds the protocol
  version.
- **Transport:** snow's `StatelessTransportState`, standard Noise transport
  messages with an explicit 64-bit nonce. The nonce is the per-session
  counter carried in the header, so packets survive reordering and
  duplication across links. AEAD comes from `ring`'s ChaCha20-Poly1305.
- **mac1:** BLAKE2s-MAC-128 keyed with BLAKE2s("mac1----" ‖ responder
  pubkey), the same construction as WireGuard (from the `blake2` crate).
- **One counter for all links.** In DUPLICATE mode a packet is encrypted
  once and the identical ciphertext is sent on every link. The receiver's
  anti-replay window is therefore also the dedup filter: copies after the
  first are rejected *before* decryption.
- **Rekey.** The client re-handshakes every 120 s. Sessions are rejected
  after 180 s or about 2^64 messages. The previous session stays valid for
  receive during the switch. The responder starts using a new session only
  after key confirmation (the first packet received under it).

## Key management and rotation

- Keys are base64 X25519 private keys in root-owned, `cygnus`-group-readable
  0640 files under `/etc/cygnus/keys/`. On the router they live in the
  config backup, optionally passphrase-encrypted (Phase 4).
- **Server key rotation:**
  1. Generate a new server key.
  2. Push the new server public key to the router.
  3. Restart the server with the new key.
  4. The router reconnects within about 2 s.

  Zero-overlap rotation, where the server accepts on two keys via mac1-based
  selection, is a Phase 4 TODO.
- **Client key rotation:**
  1. Add the new client public key to `client_public_keys` on the server.
     The list exists for exactly this.
  2. Switch the router to the new key.
  3. Remove the old key from the server.
- **PSK rotation:** the PSK must match on both ends. Rotate it the same way
  as a server key.
- **Revocation:** remove the client key from the server config and restart
  that instance.

## Least privilege (verified in the lab: `CapEff=0000000000000000`, uid `cygnus`)

- The tun device is created by a root-only `ExecStartPre=+` step, owned by
  user `cygnus`. The daemon attaches with `TUNSETIFF` and needs no
  `CAP_NET_ADMIN`.
- Per-WAN `SO_BINDTODEVICE` needs no `CAP_NET_RAW` (Linux ≥ 5.7, unbound
  socket).
- systemd sandbox, from `packaging/systemd/cygnusd@.service`:
  - empty `CapabilityBoundingSet`, `NoNewPrivileges`;
  - `ProtectSystem=strict`, `ProtectHome`, `PrivateTmp`;
  - `DevicePolicy=closed` plus `/dev/net/tun` only;
  - `RestrictAddressFamilies=AF_INET AF_INET6 AF_UNIX`, `RestrictNamespaces`;
  - `MemoryDenyWriteExecute`;
  - `SystemCallFilter=@system-service` minus privileged sets;
  - `ProtectKernel*`, `ProtectProc=invisible`;
  - read-only `/etc/cygnus`.

  The sandbox hasn't been exercised under a booted systemd in this
  container. Verify it with `systemd-analyze security cygnusd@x.service` on
  the target (Phase 1).
- Rust has `#![forbid(unsafe_op_in_unsafe_fn)]`. `unsafe` exists only in
  `sys.rs`, for the ioctl/setsockopt FFI.

## Router management plane (Phase 1)

- **Web UI = Cockpit.** It is Debian-packaged, so the Debian security team
  fixes it.
  - Logins are PAM-authenticated and served over TLS on port 9090.
  - The firewall allows 9090 and 22 only on networks marked *management*.
    By default that's the untagged LAN only. Nothing is reachable from the
    WANs; this is verified in the e2e test.
- **Privilege.** The Cygnus page runs nothing as root by itself. It calls
  `cygnusd router <cmd>` through Cockpit's superuser channel (sudo), which
  needs an admin login *and* "administrative access" turned on.
  - Every change goes through the same validator. Names, addresses and email
    fields are checked against strict character sets before anything is
    written into generated files, so there's no config injection into
    networkd, nftables or msmtp (unit-tested).
  - Applying a change requires confirmation within 120 s or it rolls back.
- **Secrets:**
  - Tunnel private keys and PSKs: `/etc/cygnus/keys/*`, 0640 root:cygnus.
    The tunnel daemon has to read its key.
  - SMTP password: 0600 root, never in `router.json`, never sent back to
    the UI.
  - **Backups contain the keys unencrypted.** Passphrase encryption is a
    Phase 4 item; until then, treat backup files like the keys themselves.
- **netd.** Root uid, but its bounding set is only
  `CAP_NET_ADMIN`/`CAP_NET_RAW`, with `ProtectSystem=strict` and a syscall
  filter. It parses nothing from the network beyond ICMP echo replies to
  its own probes.
- **Tunnel daemons are unchanged.** Still zero capabilities.
  `systemd-analyze security cygnusd@work` scores **1.4 "OK"** on the booted
  router.

## Testing of network-facing code

- `daemon/tests/malformed.rs` runs in CI on stable. It covers:
  - random and structured garbage into every parser;
  - bit-flip mutations of real handshake messages (each must fail mac1 or
    Noise);
  - forged and replayed transport packets (each must be rejected);
  - random op sequences into the FEC decoder and reorder buffer.
- `daemon/fuzz/` holds libFuzzer targets (`parse_packet`, `handshake`,
  `receive_path`). They run on a schedule in CI with nightly Rust.
- Lab: a garbage-flood test against the aggregator port is planned for
  Phase 1.

## Vulnerability response process

1. **Intake.**
   - Dependency advisories: `cargo audit` against the RustSec DB, daily in
     CI. A failure opens a GitHub issue automatically.
   - Debian security issues in the base OS are handled by Debian and applied
     by unattended-upgrades. No action is needed from us unless the compat
     check alerts.
   - Private reports: use GitHub private vulnerability reporting on this
     repo.
2. **Triage within 72 h.**
   - Is the vulnerable code reachable from the network before
     authentication (parsers, handshake, mac1)? Then it is **critical**.
   - Reachable only after authentication? **High.**
   - Local only? **Medium.**
3. **Fix.**
   - Patch on `main` with a regression test or fuzz corpus entry.
   - Bump the patch version.
   - CI builds the static `.deb`s for every supported Debian release.
4. **Release.**
   - Publish to the signed apt repo (origin "Cygnus").
   - Routers and aggregators pick it up through unattended-upgrades within
     24 h. Postinst `try-restart`s running instances. For critical issues
     you can trigger it immediately: `apt update && apt install cygnusd`, or
     a button in the UI.
5. **Disclose.** Write a GitHub security advisory after the fix is
   available, with affected versions and mitigation (e.g. a firewall rule
   restricting the aggregator port to known CGNAT ranges, if applicable).
6. **Post-mortem.** Add the class of bug to the fuzz targets and the
   malformed tests.

**Key compromise:** follow the rotation steps above, revoke the client key on
the server, and review the aggregator logs for unknown-key handshakes
(`handshake from unknown key` lines and the `cygnus_handshake_rejects_total`
metric).
