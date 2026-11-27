//! Wire format. Every parser in this module takes untrusted bytes and must
//! never panic: it returns `None`/`Err` on anything malformed. This module is
//! the main fuzz target (see `fuzz/`).
//!
//! Outer packet (UDP payload), all integers little-endian:
//!
//! ```text
//! HANDSHAKE_INIT (type 1)
//!   0  u8   type = 1
//!   1  [3]  reserved = 0
//!   4  u32  sender_index
//!   8  ..   Noise IKpsk2 message 1 (e, s, payload)    = NOISE_INIT_LEN bytes
//!   .. [16] mac1 = BLAKE2s-MAC-128(key=H("mac1----"||S_resp), all preceding bytes)
//!
//! HANDSHAKE_RESP (type 2)
//!   0  u8   type = 2
//!   1  [3]  reserved
//!   4  u32  sender_index
//!   8  u32  receiver_index
//!   12 ..   Noise message 2 (e, payload)              = NOISE_RESP_LEN bytes
//!   .. [16] mac1 (key derived from the initiator's static public key)
//!
//! DATA (type 4)
//!   0  u8   type = 4
//!   1  [3]  reserved
//!   4  u32  receiver_index
//!   8  u64  counter (AEAD nonce, also replay/dedup key)
//!   16 ..   ChaCha20-Poly1305(inner plaintext) || tag[16]
//! ```
//!
//! Inner plaintext (after decryption) starts with a 24-byte header:
//!
//! ```text
//!   0  u8   kind (DATA=1, PROBE=2, PROBE_REPLY=3, PARITY=4, KEEPALIVE=5)
//!   1  u8   link_id (link the packet was scheduled on, 0xFF = all links)
//!   2  u8   fec_k   (0 = not FEC protected)
//!   3  u8   fec_m
//!   4  u8   fec_idx (share index within the group)
//!   5  [3]  reserved
//!   8  u64  seq     (data sequence number; for PARITY the group's first seq)
//!   16 u32  send_ts (sender monotonic clock, microseconds, wrapping)
//!   20 u32  reserved
//! ```

pub const T_INIT: u8 = 1;
pub const T_RESP: u8 = 2;
pub const T_DATA: u8 = 4;

pub const OUTER_HDR: usize = 16;
pub const INNER_HDR: usize = 24;
pub const TAG: usize = 16;
pub const MAC_LEN: usize = 16;
/// Total per-packet overhead added on top of an IP packet (excluding the
/// outer IP/UDP headers).
pub const OVERHEAD: usize = OUTER_HDR + INNER_HDR + TAG;

pub const INIT_PAYLOAD_LEN: usize = 20;
pub const RESP_PAYLOAD_LEN: usize = 8;
/// e(32) + enc(s)(32+16) + enc(payload)(len+16)
pub const NOISE_INIT_LEN: usize = 32 + 48 + INIT_PAYLOAD_LEN + 16;
/// e(32) + enc(payload)(len+16)
pub const NOISE_RESP_LEN: usize = 32 + RESP_PAYLOAD_LEN + 16;
pub const INIT_LEN: usize = 8 + NOISE_INIT_LEN + MAC_LEN;
pub const RESP_LEN: usize = 12 + NOISE_RESP_LEN + MAC_LEN;

pub const K_DATA: u8 = 1;
pub const K_PROBE: u8 = 2;
pub const K_PROBE_REPLY: u8 = 3;
pub const K_PARITY: u8 = 4;
pub const K_KEEPALIVE: u8 = 5;

pub const LINK_ALL: u8 = 0xFF;
pub const MAX_LINKS: usize = 8;
pub const PROTO_VERSION: u8 = 1;
/// data sequence numbers are < 2^62 (a sender never gets near it: ~146k
/// years at 1 Mpps); anything above is malformed. Avoids overflow games.
pub const MAX_SEQ: u64 = 1 << 62;

#[derive(Debug, PartialEq, Eq)]
pub enum Outer<'a> {
    Init {
        sender: u32,
        noise: &'a [u8],
        /// bytes covered by mac1
        macced: &'a [u8],
        mac1: &'a [u8],
    },
    Resp {
        sender: u32,
        receiver: u32,
        noise: &'a [u8],
        macced: &'a [u8],
        mac1: &'a [u8],
    },
    Data {
        receiver: u32,
        counter: u64,
    },
}

fn u32_at(b: &[u8], o: usize) -> Option<u32> {
    Some(u32::from_le_bytes(b.get(o..o + 4)?.try_into().ok()?))
}
fn u64_at(b: &[u8], o: usize) -> Option<u64> {
    Some(u64::from_le_bytes(b.get(o..o + 8)?.try_into().ok()?))
}
fn u16_at(b: &[u8], o: usize) -> Option<u16> {
    Some(u16::from_le_bytes(b.get(o..o + 2)?.try_into().ok()?))
}

/// Classify an outer packet. For DATA the ciphertext is `&pkt[OUTER_HDR..]`.
pub fn parse_outer(pkt: &[u8]) -> Option<Outer<'_>> {
    let t = *pkt.first()?;
    if pkt.get(1..4)? != [0, 0, 0] {
        return None;
    }
    match t {
        T_INIT => {
            if pkt.len() != INIT_LEN {
                return None;
            }
            let split = INIT_LEN - MAC_LEN;
            Some(Outer::Init {
                sender: u32_at(pkt, 4)?,
                noise: &pkt[8..split],
                macced: &pkt[..split],
                mac1: &pkt[split..],
            })
        }
        T_RESP => {
            if pkt.len() != RESP_LEN {
                return None;
            }
            let split = RESP_LEN - MAC_LEN;
            Some(Outer::Resp {
                sender: u32_at(pkt, 4)?,
                receiver: u32_at(pkt, 8)?,
                noise: &pkt[12..split],
                macced: &pkt[..split],
                mac1: &pkt[split..],
            })
        }
        T_DATA => {
            if pkt.len() < OUTER_HDR + INNER_HDR + TAG {
                return None;
            }
            Some(Outer::Data {
                receiver: u32_at(pkt, 4)?,
                counter: u64_at(pkt, 8)?,
            })
        }
        _ => None,
    }
}

pub fn write_data_outer(buf: &mut [u8], receiver: u32, counter: u64) {
    buf[0] = T_DATA;
    buf[1..4].fill(0);
    buf[4..8].copy_from_slice(&receiver.to_le_bytes());
    buf[8..16].copy_from_slice(&counter.to_le_bytes());
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Inner {
    pub kind: u8,
    pub link: u8,
    pub fec_k: u8,
    pub fec_m: u8,
    pub fec_idx: u8,
    pub seq: u64,
    pub send_ts: u32,
}

impl Inner {
    pub fn parse(b: &[u8]) -> Option<(Inner, &[u8])> {
        if b.len() < INNER_HDR {
            return None;
        }
        let h = Inner {
            kind: b[0],
            link: b[1],
            fec_k: b[2],
            fec_m: b[3],
            fec_idx: b[4],
            seq: u64_at(b, 8)?,
            send_ts: u32_at(b, 16)?,
        };
        if !matches!(
            h.kind,
            K_DATA | K_PROBE | K_PROBE_REPLY | K_PARITY | K_KEEPALIVE
        ) {
            return None;
        }
        if h.link != LINK_ALL && h.link as usize >= MAX_LINKS {
            return None;
        }
        if h.seq >= MAX_SEQ {
            return None;
        }
        if h.kind == K_DATA || h.kind == K_PARITY {
            // FEC sanity: k+m bounded, index within group.
            let n = h.fec_k as usize + h.fec_m as usize;
            if h.fec_k > 0 && (n > 32 || h.fec_idx as usize >= n) {
                return None;
            }
            if h.kind == K_PARITY && (h.fec_k == 0 || h.fec_m == 0 || h.fec_idx < h.fec_k) {
                return None;
            }
        }
        Some((h, &b[INNER_HDR..]))
    }

    pub fn write(&self, b: &mut [u8]) {
        b[0] = self.kind;
        b[1] = self.link;
        b[2] = self.fec_k;
        b[3] = self.fec_m;
        b[4] = self.fec_idx;
        b[5..8].fill(0);
        b[8..16].copy_from_slice(&self.seq.to_le_bytes());
        b[16..20].copy_from_slice(&self.send_ts.to_le_bytes());
        b[20..24].fill(0);
    }
}

/// PROBE body (client -> server, once per link per probe interval).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Probe {
    pub id: u32,
    pub tx_ts: u32,
    pub interval_ms: u16,
    /// client's view of this link: 0=down 1=up 2=degraded
    pub state: u8,
    /// 0=active 1=standby
    pub role: u8,
    pub srtt_us: u32,
    pub loss_permille: u16,
    pub dead_misses: u8,
    pub _r: u8,
    /// configured downstream rate for this link (server uses it to pace)
    pub down_kbps: u32,
}
pub const PROBE_LEN: usize = 24;

impl Probe {
    pub fn parse(b: &[u8]) -> Option<Probe> {
        if b.len() < PROBE_LEN {
            return None;
        }
        let p = Probe {
            id: u32_at(b, 0)?,
            tx_ts: u32_at(b, 4)?,
            interval_ms: u16_at(b, 8)?,
            state: b[10],
            role: b[11],
            srtt_us: u32_at(b, 12)?,
            loss_permille: u16_at(b, 16)?,
            dead_misses: b[18],
            _r: 0,
            down_kbps: u32_at(b, 20)?,
        };
        if p.state > 2 || p.role > 1 || p.loss_permille > 1000 {
            return None;
        }
        Some(p)
    }
    pub fn write(&self, b: &mut [u8]) {
        b[0..4].copy_from_slice(&self.id.to_le_bytes());
        b[4..8].copy_from_slice(&self.tx_ts.to_le_bytes());
        b[8..10].copy_from_slice(&self.interval_ms.to_le_bytes());
        b[10] = self.state;
        b[11] = self.role;
        b[12..16].copy_from_slice(&self.srtt_us.to_le_bytes());
        b[16..18].copy_from_slice(&self.loss_permille.to_le_bytes());
        b[18] = self.dead_misses;
        b[19] = 0;
        b[20..24].copy_from_slice(&self.down_kbps.to_le_bytes());
    }
}

/// PROBE_REPLY body (server -> client, echoed on the same link).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ProbeReply {
    pub id: u32,
    pub echo_ts: u32,
}
pub const PROBE_REPLY_LEN: usize = 8;

impl ProbeReply {
    pub fn parse(b: &[u8]) -> Option<ProbeReply> {
        Some(ProbeReply {
            id: u32_at(b, 0)?,
            echo_ts: u32_at(b, 4)?,
        })
    }
    pub fn write(&self, b: &mut [u8]) {
        b[0..4].copy_from_slice(&self.id.to_le_bytes());
        b[4..8].copy_from_slice(&self.echo_ts.to_le_bytes());
    }
}

/// Decrypted INIT payload: what the client asks the server to do.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct InitPayload {
    /// wall clock nanoseconds since the UNIX epoch; must strictly increase
    /// per client (replay protection for message 1, as in WireGuard)
    pub timestamp: u64,
    pub mode: u8,
    pub fec_k: u8,
    pub fec_m: u8,
    pub version: u8,
    pub fec_flush_ms: u8,
    /// random per-process id: a change tells the server the client
    /// restarted (its data sequence numbers start over)
    pub boot_id: u32,
}

impl InitPayload {
    pub fn parse(b: &[u8]) -> Option<InitPayload> {
        if b.len() != INIT_PAYLOAD_LEN {
            return None;
        }
        let p = InitPayload {
            timestamp: u64_at(b, 0)?,
            mode: b[8],
            fec_k: b[9],
            fec_m: b[10],
            version: b[11],
            fec_flush_ms: b[12],
            boot_id: u32_at(b, 16)?,
        };
        if p.mode > 2 || p.fec_k == 0 || p.fec_k as usize + p.fec_m as usize > 32 {
            return None;
        }
        Some(p)
    }
    pub fn to_bytes(&self) -> [u8; INIT_PAYLOAD_LEN] {
        let mut b = [0u8; INIT_PAYLOAD_LEN];
        b[0..8].copy_from_slice(&self.timestamp.to_le_bytes());
        b[8] = self.mode;
        b[9] = self.fec_k;
        b[10] = self.fec_m;
        b[11] = self.version;
        b[12] = self.fec_flush_ms;
        b[16..20].copy_from_slice(&self.boot_id.to_le_bytes());
        b
    }
}

/// FEC shares carry `u16 len || ip_packet`, so a reconstructed share tells
/// us the original packet length.
pub fn share_payload_len(share: &[u8]) -> Option<usize> {
    let l = u16_at(share, 0)? as usize;
    if l + 2 > share.len() {
        return None;
    }
    Some(l)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inner_roundtrip() {
        let h = Inner {
            kind: K_PARITY,
            link: 2,
            fec_k: 2,
            fec_m: 1,
            fec_idx: 2,
            seq: 0x1122334455667788,
            send_ts: 99,
        };
        let mut b = [0u8; INNER_HDR + 3];
        h.write(&mut b);
        let (p, rest) = Inner::parse(&b).unwrap();
        assert_eq!(p, h);
        assert_eq!(rest.len(), 3);
    }

    #[test]
    fn inner_rejects_bad() {
        let mut b = [0u8; INNER_HDR];
        assert!(Inner::parse(&b).is_none()); // kind 0
        b[0] = K_DATA;
        assert!(Inner::parse(&b).is_some());
        b[1] = 9; // link out of range
        assert!(Inner::parse(&b).is_none());
        b[1] = 0;
        b[2] = 2;
        b[3] = 1;
        b[4] = 3; // idx >= k+m
        assert!(Inner::parse(&b).is_none());
        b[0] = K_PARITY;
        b[4] = 1; // parity idx < k
        assert!(Inner::parse(&b).is_none());
        assert!(Inner::parse(&b[..10]).is_none());
    }

    #[test]
    fn outer_lengths() {
        assert!(parse_outer(&[]).is_none());
        assert!(parse_outer(&[T_INIT, 0, 0, 0]).is_none());
        let mut init = vec![0u8; INIT_LEN];
        init[0] = T_INIT;
        assert!(matches!(parse_outer(&init), Some(Outer::Init { .. })));
        init[2] = 1;
        assert!(parse_outer(&init).is_none());
        let mut d = vec![0u8; OUTER_HDR + INNER_HDR + TAG];
        d[0] = T_DATA;
        assert!(matches!(parse_outer(&d), Some(Outer::Data { .. })));
        assert!(parse_outer(&d[..d.len() - 1]).is_none());
    }

    #[test]
    fn probe_roundtrip() {
        let p = Probe {
            id: 7,
            tx_ts: 8,
            interval_ms: 20,
            state: 1,
            role: 1,
            srtt_us: 12345,
            loss_permille: 10,
            dead_misses: 4,
            _r: 0,
            down_kbps: 600_000,
        };
        let mut b = [0u8; PROBE_LEN];
        p.write(&mut b);
        assert_eq!(Probe::parse(&b), Some(p));
    }

    #[test]
    fn share_len() {
        assert_eq!(share_payload_len(&[3, 0, 1, 2, 3]), Some(3));
        assert_eq!(share_payload_len(&[4, 0, 1, 2, 3]), None);
        assert_eq!(share_payload_len(&[1]), None);
    }
}
