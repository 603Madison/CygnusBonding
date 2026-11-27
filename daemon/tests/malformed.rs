//! Malformed-input robustness tests (stable toolchain, run in CI).
//! Feeds random and mutated packets to every network-facing parser and to
//! the stateful receive-side components. Must never panic, and must never
//! accept a forged or replayed packet. The libFuzzer targets in `fuzz/`
//! cover the same surfaces with coverage guidance (nightly toolchain).

use cygnusd::{crypto, fec, reorder, wire};
use std::time::{Duration, Instant};

struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn bytes(&mut self, n: usize) -> Vec<u8> {
        (0..n).map(|_| self.next() as u8).collect()
    }
}

fn iters() -> usize {
    std::env::var("MALFORMED_ITERS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(200_000)
}

#[test]
fn parsers_never_panic() {
    let mut r = Rng(0x1234_5678_9abc_def1);
    for i in 0..iters() {
        let n = (r.next() % 300) as usize;
        let mut b = r.bytes(n);
        // bias towards structurally plausible packets
        if i % 3 == 0 && !b.is_empty() {
            b[0] = [wire::T_INIT, wire::T_RESP, wire::T_DATA][i % 9 / 3];
            if b.len() > 3 {
                b[1..4].fill(0);
            }
        }
        let _ = wire::parse_outer(&b);
        if let Some((h, rest)) = wire::Inner::parse(&b) {
            let _ = (h, wire::Probe::parse(rest), wire::ProbeReply::parse(rest));
        }
        let _ = wire::InitPayload::parse(&b);
        let _ = wire::share_payload_len(&b);
    }
}

#[test]
fn handshake_rejects_garbage_and_mutations() {
    let (sp, spub) = crypto::generate_keypair().unwrap();
    let (cp, cpub) = crypto::generate_keypair().unwrap();
    let skeys = crypto::Keys {
        static_private: sp,
        static_public: spub,
        psk: [1; 32],
    };
    let ckeys = crypto::Keys {
        static_private: cp,
        static_public: cpub,
        psk: [1; 32],
    };
    let mac = crypto::Mac1::for_pubkey(&spub);
    let pl = wire::InitPayload {
        timestamp: 5,
        mode: 1,
        fec_k: 2,
        fec_m: 1,
        version: 1,
        fec_flush_ms: 2,
        boot_id: 1,
    };
    let (_, good) = crypto::Initiator::start(&ckeys, &spub, &pl).unwrap();
    let mut r = Rng(42);
    for _ in 0..(iters() / 100).max(500) {
        let mut m = good.clone();
        // flip 1-3 random bits anywhere
        for _ in 0..=(r.next() % 3) {
            let i = (r.next() as usize) % m.len();
            m[i] ^= 1 << (r.next() % 8);
        }
        if let Some(wire::Outer::Init {
            sender,
            noise,
            macced,
            mac1,
        }) = wire::parse_outer(&m)
        {
            let mac_ok = mac.verify(macced, mac1);
            // any mutation must be caught by mac1 (cheap) or Noise (AEAD)
            if mac_ok {
                assert!(crypto::respond(&skeys, sender, noise, 1).is_err() || m == good);
            }
        }
        // pure garbage of the right length
        let mut g = r.bytes(wire::INIT_LEN);
        g[0] = wire::T_INIT;
        g[1..4].fill(0);
        if let Some(wire::Outer::Init {
            sender,
            noise,
            macced,
            mac1,
        }) = wire::parse_outer(&g)
        {
            assert!(!mac.verify(macced, mac1));
            assert!(crypto::respond(&skeys, sender, noise, 1).is_err());
        }
    }
}

#[test]
fn transport_rejects_forgery_and_replay() {
    let (sp, spub) = crypto::generate_keypair().unwrap();
    let (cp, cpub) = crypto::generate_keypair().unwrap();
    let skeys = crypto::Keys {
        static_private: sp,
        static_public: spub,
        psk: [0; 32],
    };
    let ckeys = crypto::Keys {
        static_private: cp,
        static_public: cpub,
        psk: [0; 32],
    };
    let pl = wire::InitPayload {
        timestamp: 5,
        mode: 0,
        fec_k: 1,
        fec_m: 0,
        version: 1,
        fec_flush_ms: 0,
        boot_id: 1,
    };
    let (ini, m1) = crypto::Initiator::start(&ckeys, &spub, &pl).unwrap();
    let Some(wire::Outer::Init { sender, noise, .. }) = wire::parse_outer(&m1) else {
        panic!()
    };
    let (ss, _, _, m2) = crypto::respond(&skeys, sender, noise, 1).unwrap();
    let Some(wire::Outer::Resp { sender, noise, .. }) = wire::parse_outer(&m2) else {
        panic!()
    };
    let (cs, _) = ini.finish(sender, noise).unwrap();
    let mut r = Rng(7);
    let mut accepted = 0;
    for _ in 0..(iters() / 20).max(1000) {
        let len = wire::INNER_HDR + (r.next() % 1400) as usize;
        let mut buf = vec![0u8; wire::OUTER_HDR + len + wire::TAG];
        let pt = r.bytes(len);
        buf[wire::OUTER_HDR..wire::OUTER_HDR + len].copy_from_slice(&pt);
        let n = cs.seal(&mut buf, len).unwrap();
        let counter = u64::from_le_bytes(buf[8..16].try_into().unwrap());
        let mut forged = buf[..n].to_vec();
        let i = wire::OUTER_HDR + (r.next() as usize) % (n - wire::OUTER_HDR);
        forged[i] ^= 1 << (r.next() % 8);
        assert!(ss.open(counter, &mut forged).is_none(), "forgery accepted");
        let mut ok = buf[..n].to_vec();
        assert_eq!(ss.open(counter, &mut ok).map(|p| p.to_vec()), Some(pt));
        let mut again = buf[..n].to_vec();
        assert!(ss.open(counter, &mut again).is_none(), "replay accepted");
        accepted += 1;
    }
    assert!(accepted > 0);
}

#[test]
fn fec_and_reorder_survive_garbage() {
    let mut r = Rng(99);
    let t0 = Instant::now();
    let mut d = fec::Decoder::new();
    let mut ro = reorder::Reorder::new(true, 3, 100, t0);
    let mut out = 0usize;
    for i in 0..iters() {
        let now = t0 + Duration::from_micros(i as u64 * 10);
        let seq = r.next() % 5000;
        let k = (r.next() % 17) as u8;
        let m = (r.next() % 17) as u8;
        let idx = (r.next() % 40) as u8;
        let plen = (r.next() % 64) as usize;
        let p = r.bytes(plen);
        match r.next() % 3 {
            0 => d.add_data(seq, idx, k.max(1), m, &p, now),
            1 => {
                for (s, pkt) in d.add_parity(seq, idx, k.max(1), m.max(1), &p, now) {
                    ro.push(s, pkt, now, &mut |_| out += 1);
                }
            }
            _ => ro.push(seq, p, now, &mut |_| out += 1),
        }
        ro.observe((r.next() % 10) as usize, seq, r.next() as u32, now);
        if i % 100 == 0 {
            ro.tick(now, &mut |_| out += 1);
            d.expire(now, Duration::from_secs(1));
        }
    }
    assert!(out > 0);
}
