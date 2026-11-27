//! Adaptive reorder buffer + sequence dedup on the receive side.
//!
//! Packets striped over links with different latency arrive out of order.
//! We hold out-of-order packets until the gap is filled, or until either:
//!  * the gap has been open longer than the adaptive timeout, which tracks
//!    the measured one-way-delay spread between the links currently carrying
//!    data (sender timestamps vs. receiver clock: the unknown clock offset
//!    is the same for all links, so differences are exact), or
//!  * (non-FEC only) every recently active link has already delivered a
//!    later sequence number. Links are FIFO, so the missing packet is lost.
//!
//! With `enabled = false` (DUPLICATE default) packets are delivered as soon
//! as the first copy arrives and duplicates are dropped.

use crate::replay::Window;
use crate::wire::MAX_LINKS;
use std::collections::BTreeMap;
use std::time::{Duration, Instant};

#[derive(Default, Debug, Clone, Copy)]
struct Owd {
    init: bool,
    ewma: f64,
    dev: f64,
    last_seq: u64,
    last_rx: Option<Instant>,
}

pub struct Reorder {
    pub enabled: bool,
    pub early_loss: bool,
    next: u64,
    started: bool,
    buf: BTreeMap<u64, Vec<u8>>,
    gap_since: Option<Instant>,
    seen: Window,
    min: Duration,
    max: Duration,
    pub extra: Duration,
    pub timeout: Duration,
    owd: [Owd; MAX_LINKS],
    owd_base: Option<u32>,
    epoch: Instant,
    // stats
    pub delivered: u64,
    pub dups: u64,
    pub late: u64,
    pub gaps_timeout: u64,
    pub gaps_inferred: u64,
    pub held_max: usize,
    pub resets: u64,
    highest: Option<u64>,
}

const MAX_HELD: usize = 16384;
/// a sequence number this far below the highest seen means a peer restart
const RESET_GAP: u64 = 1 << 16;
/// a jump this far ahead is not plausible traffic either
const RESET_JUMP: u64 = 1 << 30;

impl Reorder {
    pub fn new(enabled: bool, min_ms: u32, max_ms: u32, epoch: Instant) -> Self {
        Reorder {
            enabled,
            early_loss: true,
            next: 0,
            started: false,
            buf: BTreeMap::new(),
            gap_since: None,
            seen: Window::new(17),
            min: Duration::from_millis(min_ms as u64),
            max: Duration::from_millis(max_ms as u64),
            extra: Duration::ZERO,
            timeout: Duration::from_millis(min_ms as u64),
            owd: [Owd::default(); MAX_LINKS],
            owd_base: None,
            epoch,
            delivered: 0,
            dups: 0,
            late: 0,
            gaps_timeout: 0,
            gaps_inferred: 0,
            held_max: 0,
            resets: 0,
            highest: None,
        }
    }

    fn reset(&mut self) {
        self.buf.clear();
        self.gap_since = None;
        self.seen = Window::new(17);
        self.started = false;
        self.highest = None;
        self.resets += 1;
    }

    /// Track one-way delay of a data packet received on `link`.
    pub fn observe(&mut self, link: usize, seq: u64, send_ts: u32, now: Instant) {
        if link >= MAX_LINKS {
            return;
        }
        let rx_us = now.duration_since(self.epoch).as_micros() as u32;
        let d = rx_us.wrapping_sub(send_ts);
        let base = *self.owd_base.get_or_insert(d);
        let rel = d.wrapping_sub(base) as i32 as f64;
        let o = &mut self.owd[link];
        if !o.init {
            o.init = true;
            o.ewma = rel;
            o.dev = 0.0;
        } else {
            o.dev = 0.875 * o.dev + 0.125 * (rel - o.ewma).abs();
            o.ewma = 0.9 * o.ewma + 0.1 * rel;
        }
        if seq > o.last_seq || o.last_rx.is_none() {
            o.last_seq = seq;
        }
        o.last_rx = Some(now);
    }

    fn active(&self, now: Instant) -> impl Iterator<Item = &Owd> {
        let horizon = Duration::from_millis(200);
        self.owd
            .iter()
            .filter(move |o| o.init && o.last_rx.is_some_and(|t| now.duration_since(t) < horizon))
    }

    fn recompute_timeout(&mut self, now: Instant) {
        let mut lo = f64::MAX;
        let mut hi = f64::MIN;
        for o in self.active(now) {
            lo = lo.min(o.ewma);
            hi = hi.max(o.ewma + 3.0 * o.dev);
        }
        let spread_us = if lo <= hi { hi - lo } else { 0.0 };
        let t = Duration::from_micros(spread_us.max(0.0) as u64) + self.extra + self.min;
        self.timeout = t.clamp(self.min, self.max);
    }

    /// Hand a packet to the buffer; `out` is called for each packet ready
    /// for delivery, in order.
    pub fn push(&mut self, seq: u64, pkt: Vec<u8>, now: Instant, out: &mut impl FnMut(&[u8])) {
        if seq >= crate::wire::MAX_SEQ {
            return;
        }
        // The peer restarted (its sequence starts again near 1) or jumped
        // absurdly far ahead: start over instead of treating every packet
        // as "too old" forever.
        if self
            .highest
            .is_some_and(|h| seq + RESET_GAP < h || seq > h + RESET_JUMP)
        {
            self.reset();
        }
        self.highest = Some(self.highest.map_or(seq, |h| h.max(seq)));
        if !self.seen.check(seq) {
            self.dups += 1;
            return;
        }
        if !self.enabled {
            self.seen.update(seq);
            self.delivered += 1;
            out(&pkt);
            return;
        }
        if !self.started {
            self.started = true;
            self.next = seq;
        }
        if seq < self.next {
            // we already gave up on this one; deliver late rather than drop
            self.seen.update(seq);
            self.late += 1;
            self.delivered += 1;
            out(&pkt);
            return;
        }
        if seq == self.next {
            self.seen.update(seq);
            self.delivered += 1;
            out(&pkt);
            self.next += 1;
            self.drain(out);
        } else {
            if self.buf.contains_key(&seq) {
                self.dups += 1;
                return;
            }
            self.buf.insert(seq, pkt);
            self.gap_since.get_or_insert(now);
            self.held_max = self.held_max.max(self.buf.len());
            if self.buf.len() > MAX_HELD {
                self.skip_gap(out);
                self.gaps_timeout += 1;
            }
        }
    }

    fn drain(&mut self, out: &mut impl FnMut(&[u8])) {
        while let Some(e) = self.buf.first_entry() {
            if *e.key() != self.next {
                break;
            }
            let p = e.remove();
            self.seen.update(self.next);
            self.delivered += 1;
            out(&p);
            self.next += 1;
        }
        if self.buf.is_empty() {
            self.gap_since = None;
        }
    }

    fn skip_gap(&mut self, out: &mut impl FnMut(&[u8])) {
        if let Some((&s, _)) = self.buf.first_key_value() {
            self.next = s;
            self.gap_since = None;
            self.drain(out);
            if !self.buf.is_empty() {
                // a new gap starts now
                self.gap_since = Some(Instant::now());
            }
        }
    }

    /// Periodic: release gaps that timed out or are provably lost.
    pub fn tick(&mut self, now: Instant, out: &mut impl FnMut(&[u8])) {
        self.recompute_timeout(now);
        if !self.enabled {
            return;
        }
        while let Some(since) = self.gap_since {
            let timed_out = now.duration_since(since) >= self.timeout;
            let inferred = self.early_loss && {
                let mut any = false;
                let mut all = true;
                for o in self.active(now) {
                    any = true;
                    if o.last_seq <= self.next {
                        all = false;
                    }
                }
                any && all
            };
            if timed_out || inferred {
                if timed_out {
                    self.gaps_timeout += 1;
                } else {
                    self.gaps_inferred += 1;
                }
                let before = self.next;
                self.skip_gap(out);
                if self.next == before {
                    break;
                }
            } else {
                break;
            }
        }
    }

    pub fn held(&self) -> usize {
        self.buf.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn collect(r: &mut Reorder, seq: u64, now: Instant) -> Vec<u64> {
        let mut v = Vec::new();
        r.push(seq, seq.to_le_bytes().to_vec(), now, &mut |p| {
            v.push(u64::from_le_bytes(p.try_into().unwrap()))
        });
        v
    }

    #[test]
    fn in_order_and_dups() {
        let now = Instant::now();
        let mut r = Reorder::new(true, 5, 100, now);
        assert_eq!(collect(&mut r, 1, now), vec![1]);
        assert_eq!(collect(&mut r, 3, now), Vec::<u64>::new());
        assert_eq!(collect(&mut r, 2, now), vec![2, 3]);
        assert_eq!(collect(&mut r, 2, now), Vec::<u64>::new());
        assert_eq!(r.dups, 1);
    }

    #[test]
    fn timeout_releases() {
        let t0 = Instant::now();
        let mut r = Reorder::new(true, 5, 100, t0);
        r.early_loss = false;
        collect(&mut r, 0, t0);
        collect(&mut r, 2, t0);
        let mut v = Vec::new();
        r.tick(t0 + Duration::from_millis(1), &mut |p| v.push(p[0]));
        assert!(v.is_empty());
        r.tick(t0 + Duration::from_millis(6), &mut |p| v.push(p[0]));
        assert_eq!(v, vec![2]);
        // late arrival of 1 is still delivered
        assert_eq!(collect(&mut r, 1, t0), vec![1]);
        assert_eq!(r.late, 1);
    }

    #[test]
    fn disabled_dedups_only() {
        let t0 = Instant::now();
        let mut r = Reorder::new(false, 5, 100, t0);
        assert_eq!(collect(&mut r, 5, t0), vec![5]);
        assert_eq!(collect(&mut r, 3, t0), vec![3]);
        assert_eq!(collect(&mut r, 5, t0), Vec::<u64>::new());
    }

    #[test]
    fn peer_restart_resets_sequence() {
        let t0 = Instant::now();
        for en in [true, false] {
            let mut r = Reorder::new(en, 5, 100, t0);
            for s in 1..200_000u64 {
                collect(&mut r, s, t0);
            }
            // peer restarted: sequence starts again at 1
            assert_eq!(collect(&mut r, 1, t0), vec![1], "enabled={en}");
            assert_eq!(collect(&mut r, 2, t0), vec![2]);
            assert_eq!(r.resets, 1);
        }
    }

    #[test]
    fn extreme_seq_no_overflow() {
        let t0 = Instant::now();
        let mut r = Reorder::new(true, 5, 100, t0);
        collect(&mut r, u64::MAX, t0);
        collect(&mut r, u64::MAX - 1, t0);
        collect(&mut r, 5, t0);
        collect(&mut r, crate::wire::MAX_SEQ - 1, t0);
        r.tick(t0 + Duration::from_secs(1), &mut |_| {});
    }

    #[test]
    fn inferred_loss() {
        let t0 = Instant::now();
        let mut r = Reorder::new(true, 50, 100, t0);
        // two links both moved past seq 1 => 1 is lost
        r.observe(0, 0, 0, t0);
        collect(&mut r, 0, t0);
        r.observe(0, 2, 0, t0);
        collect(&mut r, 2, t0);
        r.observe(1, 3, 0, t0);
        collect(&mut r, 3, t0);
        let mut v = Vec::new();
        r.tick(t0, &mut |p| v.push(p[0]));
        assert_eq!(v, vec![2, 3]);
        assert_eq!(r.gaps_inferred, 1);
    }
}
