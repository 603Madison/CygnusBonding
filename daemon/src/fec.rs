//! Systematic Reed-Solomon erasure coding over GF(2^8)
//! (`reed-solomon-erasure` crate). Data packets are sent immediately (never
//! delayed by FEC); parity shares are emitted when a group fills up to `k`
//! data packets or when `flush` expires, in which case the group is
//! shortened to the k' packets it has (k'=1 degenerates to duplication,
//! which is what you want for sparse traffic such as VoIP or ping).
//!
//! A share's plaintext is `u16 len || packet`, zero padded to the longest
//! share in the group, so reconstruction recovers the original length.

use reed_solomon_erasure::galois_8::ReedSolomon;
use std::collections::HashMap;
use std::time::{Duration, Instant};

pub struct Group {
    pub seq0: u64,
    pub shares: Vec<Vec<u8>>, // u16 len || data (unpadded)
    pub started: Instant,
    /// link slots used for the data shares so far (parity goes elsewhere)
    pub links: Vec<usize>,
}

pub struct Encoder {
    pub k: usize,
    pub m: usize,
    pub flush: Duration,
    pub cur: Option<Group>,
    codecs: HashMap<(usize, usize), ReedSolomon>,
}

pub struct Parity {
    pub seq0: u64,
    pub k: u8,
    pub m: u8,
    pub idx: u8,
    pub data: Vec<u8>,
}

fn codec(cache: &mut HashMap<(usize, usize), ReedSolomon>, k: usize, m: usize) -> &ReedSolomon {
    cache
        .entry((k, m))
        .or_insert_with(|| ReedSolomon::new(k, m).expect("valid k,m"))
}

impl Encoder {
    pub fn new(k: usize, m: usize, flush: Duration) -> Self {
        Encoder {
            k,
            m,
            flush,
            cur: None,
            codecs: HashMap::new(),
        }
    }

    /// Register a data packet. Returns its index in the current group.
    pub fn add(&mut self, seq: u64, pkt: &[u8], link: usize, now: Instant) -> u8 {
        let g = self.cur.get_or_insert_with(|| Group {
            seq0: seq,
            shares: Vec::new(),
            started: now,
            links: Vec::new(),
        });
        debug_assert_eq!(g.seq0 + g.shares.len() as u64, seq);
        let mut s = Vec::with_capacity(pkt.len() + 2);
        s.extend_from_slice(&(pkt.len() as u16).to_le_bytes());
        s.extend_from_slice(pkt);
        g.shares.push(s);
        g.links.push(link);
        (g.shares.len() - 1) as u8
    }

    pub fn full(&self, k_eff: usize) -> bool {
        self.cur.as_ref().is_some_and(|g| g.shares.len() >= k_eff)
    }
    pub fn expired(&self, now: Instant) -> bool {
        self.cur
            .as_ref()
            .is_some_and(|g| now.duration_since(g.started) >= self.flush)
    }

    /// Close the current group and compute its parity shares.
    pub fn close(&mut self, m: usize) -> Option<(Vec<usize>, Vec<Parity>)> {
        let g = self.cur.take()?;
        let k = g.shares.len();
        if m == 0 || k == 0 {
            return Some((g.links, Vec::new()));
        }
        let len = g.shares.iter().map(|s| s.len()).max().unwrap();
        let mut shards: Vec<Vec<u8>> = g
            .shares
            .into_iter()
            .map(|mut s| {
                s.resize(len, 0);
                s
            })
            .collect();
        for _ in 0..m {
            shards.push(vec![0u8; len]);
        }
        codec(&mut self.codecs, k, m).encode(&mut shards).ok()?;
        let par = shards
            .drain(k..)
            .enumerate()
            .map(|(j, data)| Parity {
                seq0: g.seq0,
                k: k as u8,
                m: m as u8,
                idx: (k + j) as u8,
                data,
            })
            .collect();
        Some((g.links, par))
    }
}

struct DGroup {
    k: Option<usize>, // actual k, learned from parity
    m: usize,
    shards: Vec<Option<Vec<u8>>>,
    done: bool,
    created: Instant,
    shard_len: usize,
}

pub struct Decoder {
    groups: HashMap<u64, DGroup>,
    codecs: HashMap<(usize, usize), ReedSolomon>,
    pub recovered: u64,
    pub unrecoverable: u64,
}

const MAX_GROUPS: usize = 4096;

impl Default for Decoder {
    fn default() -> Self {
        Self::new()
    }
}

impl Decoder {
    pub fn new() -> Self {
        Decoder {
            groups: HashMap::new(),
            codecs: HashMap::new(),
            recovered: 0,
            unrecoverable: 0,
        }
    }

    fn group(&mut self, seq0: u64, n: usize, now: Instant) -> &mut DGroup {
        if self.groups.len() >= MAX_GROUPS && !self.groups.contains_key(&seq0) {
            // bound memory under attack/garbage: drop the oldest groups
            let mut v: Vec<(u64, Instant)> =
                self.groups.iter().map(|(k, g)| (*k, g.created)).collect();
            v.sort_by_key(|x| x.1);
            for (k, _) in v.into_iter().take(MAX_GROUPS / 4) {
                self.groups.remove(&k);
            }
        }
        let g = self.groups.entry(seq0).or_insert_with(|| DGroup {
            k: None,
            m: 0,
            shards: Vec::new(),
            done: false,
            created: now,
            shard_len: 0,
        });
        if g.shards.len() < n {
            g.shards.resize(n, None);
        }
        g
    }

    /// Record a data share (`pkt` is the raw IP packet).
    pub fn add_data(&mut self, seq: u64, idx: u8, nominal_k: u8, m: u8, pkt: &[u8], now: Instant) {
        let Some(seq0) = seq.checked_sub(idx as u64) else {
            return;
        };
        let n = nominal_k as usize + m as usize;
        let g = self.group(seq0, n, now);
        if g.done || idx as usize >= g.shards.len() {
            return;
        }
        let mut s = Vec::with_capacity(pkt.len() + 2);
        s.extend_from_slice(&(pkt.len() as u16).to_le_bytes());
        s.extend_from_slice(pkt);
        g.shards[idx as usize] = Some(s);
    }

    /// Record a parity share; returns recovered (seq, packet) pairs.
    pub fn add_parity(
        &mut self,
        seq0: u64,
        idx: u8,
        k: u8,
        m: u8,
        data: &[u8],
        now: Instant,
    ) -> Vec<(u64, Vec<u8>)> {
        let (k, m) = (k as usize, m as usize);
        let g = self.group(seq0, k + m, now);
        if g.done {
            return Vec::new();
        }
        if g.k.is_some_and(|gk| gk != k) || (g.shard_len != 0 && g.shard_len != data.len()) {
            return Vec::new(); // inconsistent; ignore
        }
        g.k = Some(k);
        g.m = m;
        g.shard_len = data.len();
        g.shards.truncate(k + m);
        if g.shards.len() < k + m {
            g.shards.resize(k + m, None);
        }
        if (idx as usize) < k || idx as usize >= k + m {
            return Vec::new();
        }
        g.shards[idx as usize] = Some(data.to_vec());
        self.try_recover(seq0)
    }

    fn try_recover(&mut self, seq0: u64) -> Vec<(u64, Vec<u8>)> {
        let Some(g) = self.groups.get_mut(&seq0) else {
            return Vec::new();
        };
        let Some(k) = g.k else { return Vec::new() };
        let missing: Vec<usize> = (0..k).filter(|&i| g.shards[i].is_none()).collect();
        if missing.is_empty() {
            g.done = true;
            return Vec::new();
        }
        let have = g.shards.iter().filter(|s| s.is_some()).count();
        if have < k {
            return Vec::new();
        }
        let len = g.shard_len;
        if g.shards.iter().flatten().any(|s| s.len() > len) {
            g.done = true;
            self.unrecoverable += 1;
            return Vec::new();
        }
        for s in g.shards.iter_mut().flatten() {
            s.resize(len, 0);
        }
        let m = g.m;
        let mut shards = std::mem::take(&mut g.shards);
        g.done = true;
        let rs = codec(&mut self.codecs, k, m);
        if rs.reconstruct_data(&mut shards).is_err() {
            self.unrecoverable += 1;
            return Vec::new();
        }
        let mut out = Vec::new();
        for i in missing {
            if let Some(s) = &shards[i]
                && let (Some(l), Some(seq)) = (
                    crate::wire::share_payload_len(s),
                    seq0.checked_add(i as u64),
                )
            {
                out.push((seq, s[2..2 + l].to_vec()));
            }
        }
        self.recovered += out.len() as u64;
        out
    }

    pub fn expire(&mut self, now: Instant, max_age: Duration) {
        self.groups
            .retain(|_, g| now.duration_since(g.created) < max_age);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recover_one_lost() {
        let now = Instant::now();
        let mut e = Encoder::new(2, 1, Duration::from_millis(2));
        let p0 = vec![1u8; 100];
        let p1 = vec![2u8; 60];
        e.add(10, &p0, 0, now);
        e.add(11, &p1, 1, now);
        let (_links, par) = e.close(1).unwrap();
        assert_eq!(par.len(), 1);
        let mut d = Decoder::new();
        // p0 lost, p1 + parity arrive
        d.add_data(11, 1, 2, 1, &p1, now);
        let r = d.add_parity(10, par[0].idx, par[0].k, par[0].m, &par[0].data, now);
        assert_eq!(r, vec![(10, p0.clone())]);
        // second parity copy / late data are harmless
        let r = d.add_parity(10, par[0].idx, par[0].k, par[0].m, &par[0].data, now);
        assert!(r.is_empty());
        d.add_data(10, 0, 2, 1, &p0, now);
    }

    #[test]
    fn shortened_group_is_duplication() {
        let now = Instant::now();
        let mut e = Encoder::new(4, 1, Duration::from_millis(2));
        let p = vec![9u8; 33];
        e.add(5, &p, 0, now);
        let (_, par) = e.close(1).unwrap();
        assert_eq!(par[0].k, 1);
        let mut d = Decoder::new();
        let r = d.add_parity(5, 1, 1, 1, &par[0].data, now);
        assert_eq!(r, vec![(5, p)]);
    }

    #[test]
    fn k3_m2_two_lost() {
        let now = Instant::now();
        let mut e = Encoder::new(3, 2, Duration::from_millis(2));
        let pk: Vec<Vec<u8>> = (0..3).map(|i| vec![i as u8 + 1; 50 + i * 10]).collect();
        for (i, p) in pk.iter().enumerate() {
            e.add(100 + i as u64, p, i, now);
        }
        let (_, par) = e.close(2).unwrap();
        let mut d = Decoder::new();
        d.add_data(102, 2, 3, 2, &pk[2], now);
        let r1 = d.add_parity(100, par[0].idx, 3, 2, &par[0].data, now);
        assert!(r1.is_empty());
        let mut r = d.add_parity(100, par[1].idx, 3, 2, &par[1].data, now);
        r.sort();
        assert_eq!(r, vec![(100, pk[0].clone()), (101, pk[1].clone())]);
    }

    #[test]
    fn garbage_does_not_panic() {
        let now = Instant::now();
        let mut d = Decoder::new();
        d.add_data(0, 5, 2, 1, &[1, 2, 3], now); // idx beyond n: ignored (seq underflow)
        d.add_data(3, 2, 2, 1, &[1, 2, 3], now);
        let _ = d.add_parity(1, 2, 2, 1, &[0u8; 3], now); // shard shorter than data
        let _ = d.add_parity(1, 2, 3, 1, &[0u8; 10], now); // inconsistent k
        let _ = d.add_parity(9, 1, 1, 1, &[], now);
    }
}
