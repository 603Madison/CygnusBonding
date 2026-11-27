//! Per-link health: probing, RTT/jitter/loss estimation, state machine with
//! hysteresis, and a virtual queue used by the schedulers.
//!
//! Client side: probes are sent on every link every `interval_ms`; the
//! server echoes them on the same link. Detection is purely time based:
//! a link is DOWN when no reply arrived for
//! `max(dead_misses * interval, srtt + 4*rttvar + interval)`.
//! Server side: a link is DOWN when no probe arrived for the same budget,
//! or when the client's last report says DOWN (downstream broken).

use crate::config::{ProbeCfg, Role};
use std::collections::VecDeque;
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum State {
    Down = 0,
    Up = 1,
    Degraded = 2,
}
impl State {
    pub fn from_u8(v: u8) -> State {
        match v {
            1 => State::Up,
            2 => State::Degraded,
            _ => State::Down,
        }
    }
    pub fn name(self) -> &'static str {
        match self {
            State::Down => "down",
            State::Up => "up",
            State::Degraded => "degraded",
        }
    }
}

#[derive(Debug)]
pub struct Health {
    pub cfg: ProbeCfg,
    pub state: State,
    pub srtt_us: f64,
    pub rttvar_us: f64,
    pub min_rtt_us: f64,
    min_rtt_epoch: Instant,
    pub last_rx: Option<Instant>,
    pub next_probe_id: u32,
    /// (probe id, sent at, answered)
    outstanding: VecDeque<(u32, Instant, bool)>,
    consecutive_ok: u32,
    pub loss: f32,
    pub transitions: u64,
    pub last_change: Instant,
    pub probes_sent: u64,
    pub probes_answered: u64,
    /// after recovering from DOWN the link stays DEGRADED until this time
    /// (flap damping: doubles on each flap, decays when stable)
    pub probation_until: Option<Instant>,
    flaps: u32,
    last_down: Option<Instant>,
}

impl Health {
    pub fn new(cfg: ProbeCfg) -> Self {
        let now = Instant::now();
        Health {
            cfg,
            state: State::Down,
            srtt_us: 0.0,
            rttvar_us: 0.0,
            min_rtt_us: f64::MAX,
            min_rtt_epoch: now,
            last_rx: None,
            next_probe_id: 1,
            outstanding: VecDeque::new(),
            consecutive_ok: 0,
            loss: 0.0,
            transitions: 0,
            last_change: now,
            probes_sent: 0,
            probes_answered: 0,
            probation_until: None,
            flaps: 0,
            last_down: None,
        }
    }

    pub fn interval(&self) -> Duration {
        Duration::from_millis(self.cfg.interval_ms as u64)
    }

    pub fn dead_after(&self) -> Duration {
        let a = self.cfg.dead_misses as f64 * self.cfg.interval_ms as f64 * 1000.0;
        let b = self.srtt_us + 4.0 * self.rttvar_us + self.cfg.interval_ms as f64 * 1000.0;
        Duration::from_micros(a.max(b) as u64)
    }

    pub fn on_probe_sent(&mut self, now: Instant) -> u32 {
        let id = self.next_probe_id;
        self.next_probe_id = self.next_probe_id.wrapping_add(1);
        self.outstanding.push_back((id, now, false));
        while self.outstanding.len() > self.cfg.window as usize {
            self.outstanding.pop_front();
        }
        self.probes_sent += 1;
        id
    }

    pub fn on_reply(&mut self, id: u32, rtt: Duration, now: Instant) {
        let Some(e) = self.outstanding.iter_mut().find(|e| e.0 == id) else {
            return; // too old / unknown
        };
        if e.2 {
            return;
        }
        e.2 = true;
        self.probes_answered += 1;
        let r = rtt.as_micros() as f64;
        if self.srtt_us == 0.0 {
            self.srtt_us = r;
            self.rttvar_us = r / 2.0;
        } else {
            self.rttvar_us = 0.75 * self.rttvar_us + 0.25 * (self.srtt_us - r).abs();
            self.srtt_us = 0.875 * self.srtt_us + 0.125 * r;
        }
        // baseline: windowed minimum, refreshed every 30 s
        if now.duration_since(self.min_rtt_epoch) > Duration::from_secs(30) {
            self.min_rtt_us = self.srtt_us.min(r);
            self.min_rtt_epoch = now;
        }
        self.min_rtt_us = self.min_rtt_us.min(r);
        self.last_rx = Some(now);
        self.consecutive_ok += 1;
    }

    /// Re-evaluate state. Returns true on a state transition.
    pub fn evaluate(&mut self, now: Instant) -> bool {
        // loss over probes that are old enough to have been answered
        // before the first RTT sample, assume up to 1 s (like TCP's initial RTO)
        let grace = if self.srtt_us == 0.0 {
            Duration::from_secs(1)
        } else {
            Duration::from_micros((self.srtt_us + 4.0 * self.rttvar_us) as u64 + 20_000)
        };
        let (mut n, mut lost) = (0u32, 0u32);
        for &(_, t, ok) in &self.outstanding {
            if now.duration_since(t) > grace {
                n += 1;
                if !ok {
                    lost += 1;
                }
            }
        }
        // a probe that timed out breaks the "consecutive ok" run
        if let Some(&(_, t, ok)) = self
            .outstanding
            .iter()
            .rev()
            .find(|e| now.duration_since(e.1) > grace)
            && !ok
            && self.last_rx.is_none_or(|r| r < t)
        {
            self.consecutive_ok = 0;
        }
        self.loss = if n > 0 { lost as f32 / n as f32 } else { 0.0 };

        let alive = self
            .last_rx
            .is_some_and(|r| now.duration_since(r) < self.dead_after());
        if alive && self.state == State::Down && self.consecutive_ok >= self.cfg.up_probes as u32 {
            // recovering: probes lost during the outage are not "loss", but
            // the link has to prove itself during a probation period
            self.outstanding.retain(|e| e.2);
            self.loss = 0.0;
            if self.last_down.is_some() {
                let p = Duration::from_millis(self.cfg.probation_ms as u64)
                    * (1u32 << self.flaps.min(5));
                self.probation_until = Some(now + p);
            }
        }
        let on_probation = self.probation_until.is_some_and(|t| now < t);
        let recovering =
            self.state == State::Down && self.consecutive_ok < self.cfg.up_probes as u32;
        let new = if !alive || recovering {
            State::Down
        } else {
            let lat_bad = self.min_rtt_us < f64::MAX
                && self.srtt_us > self.min_rtt_us + self.cfg.latency_degraded_ms as f64 * 1000.0;
            let loss_bad = self.loss * 100.0 > self.cfg.loss_degraded_pct;
            // hysteresis: leave DEGRADED only when well below threshold
            let loss_ok = self.loss * 100.0 < self.cfg.loss_degraded_pct / 2.0;
            let stay_degraded = self.state == State::Degraded && !loss_ok;
            if lat_bad || loss_bad || on_probation || stay_degraded {
                State::Degraded
            } else {
                State::Up
            }
        };
        if !alive {
            // (probes lost during an outage are discarded at recovery, see
            // above; never drop outstanding probes here, or replies slower
            // than the grace period could never be matched)
            self.consecutive_ok = 0;
        }
        if new == State::Down && self.state != State::Down {
            // flap accounting: a down within 60 s of the previous one is a flap
            if self
                .last_down
                .is_some_and(|t| now.duration_since(t) < Duration::from_secs(60))
            {
                self.flaps = (self.flaps + 1).min(10);
            } else {
                self.flaps = 0;
            }
            self.last_down = Some(now);
        }
        if new != self.state {
            self.state = new;
            self.transitions += 1;
            self.last_change = now;
            true
        } else {
            false
        }
    }
}

/// Virtual queue: models the bytes we've handed to a link that have not
/// yet drained at its configured rate. Used for earliest-delivery
/// scheduling and to protect slow links from being overrun.
#[derive(Debug)]
pub struct VQueue {
    pub rate_bps: f64,
    backlog_bits: f64,
    last: Instant,
}
impl VQueue {
    pub fn new(kbps: u32) -> Self {
        VQueue {
            rate_bps: if kbps == 0 {
                10e9
            } else {
                kbps as f64 * 1000.0
            },
            backlog_bits: 0.0,
            last: Instant::now(),
        }
    }
    pub fn set_kbps(&mut self, kbps: u32) {
        self.rate_bps = if kbps == 0 {
            10e9
        } else {
            kbps as f64 * 1000.0
        };
    }
    fn drain(&mut self, now: Instant) {
        let dt = now.saturating_duration_since(self.last).as_secs_f64();
        self.backlog_bits = (self.backlog_bits - dt * self.rate_bps).max(0.0);
        self.last = now;
    }
    /// queueing delay (seconds) a packet of `bytes` would see
    pub fn delay(&mut self, now: Instant, bytes: usize) -> f64 {
        self.drain(now);
        (self.backlog_bits + bytes as f64 * 8.0) / self.rate_bps
    }
    pub fn push(&mut self, bytes: usize) {
        self.backlog_bits += bytes as f64 * 8.0;
    }
}

/// Server-side view of a link, built from client probes.
#[derive(Debug)]
pub struct RemoteView {
    pub last_probe: Option<Instant>,
    pub reported: State,
    pub role: Role,
    pub interval_ms: u16,
    pub dead_misses: u8,
    pub srtt_us: u32,
    pub loss_permille: u16,
    pub down_kbps: u32,
}
impl Default for RemoteView {
    fn default() -> Self {
        RemoteView {
            last_probe: None,
            reported: State::Down,
            role: Role::Active,
            interval_ms: 20,
            dead_misses: 4,
            srtt_us: 0,
            loss_permille: 0,
            down_kbps: 0,
        }
    }
}
impl RemoteView {
    pub fn state(&self, now: Instant) -> State {
        let Some(t) = self.last_probe else {
            return State::Down;
        };
        let budget = Duration::from_millis(
            (self.interval_ms as u64 * self.dead_misses as u64)
                .max(self.interval_ms as u64 + self.srtt_us as u64 / 1000),
        );
        if now.duration_since(t) > budget {
            State::Down
        } else {
            self.reported
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg() -> ProbeCfg {
        ProbeCfg {
            interval_ms: 20,
            dead_misses: 4,
            up_probes: 3,
            loss_degraded_pct: 10.0,
            latency_degraded_ms: 100,
            window: 50,
            probation_ms: 1000,
        }
    }

    #[test]
    fn up_down_cycle() {
        let mut h = Health::new(cfg());
        let t0 = Instant::now();
        let mut t = t0;
        // healthy: 10 ms RTT
        for _ in 0..20 {
            let id = h.on_probe_sent(t);
            h.on_reply(id, Duration::from_millis(10), t + Duration::from_millis(10));
            t += Duration::from_millis(20);
            h.evaluate(t);
        }
        assert_eq!(h.state, State::Up);
        // cut: probes go unanswered; must go down within ~dead_after
        let cut = t;
        let mut down_at = None;
        for _ in 0..50 {
            h.on_probe_sent(t);
            t += Duration::from_millis(5);
            if h.evaluate(t) && h.state == State::Down {
                down_at = Some(t);
                break;
            }
        }
        let d = down_at.expect("went down").duration_since(cut);
        assert!(d <= Duration::from_millis(100), "{d:?}");
        // recovery needs up_probes consecutive replies
        for i in 0..3 {
            let id = h.on_probe_sent(t);
            h.on_reply(id, Duration::from_millis(10), t);
            h.evaluate(t);
            if i < 2 {
                assert_eq!(h.state, State::Down);
            }
            t += Duration::from_millis(20);
        }
        // first flap: back in service but on probation (DEGRADED) for 1 s
        assert_eq!(h.state, State::Degraded);
        for _ in 0..60 {
            let id = h.on_probe_sent(t);
            h.on_reply(id, Duration::from_millis(10), t);
            t += Duration::from_millis(20);
            h.evaluate(t);
        }
        assert_eq!(h.state, State::Up);
    }

    /// Regression: a link whose RTT exceeds the probe interval (and the
    /// initial loss grace) must still come up.
    #[test]
    fn slow_link_comes_up() {
        let mut h = Health::new(cfg());
        let t0 = Instant::now();
        let rtt = Duration::from_millis(60);
        let mut sent: Vec<(u32, Instant)> = Vec::new();
        let mut t = t0;
        while t < t0 + Duration::from_millis(600) {
            sent.push((h.on_probe_sent(t), t));
            // deliver replies whose RTT has elapsed
            sent.retain(|&(id, st)| {
                if st + rtt <= t {
                    h.on_reply(id, rtt, t);
                    false
                } else {
                    true
                }
            });
            h.evaluate(t);
            t += Duration::from_millis(20);
        }
        assert_eq!(
            h.state,
            State::Up,
            "srtt={} ok={}",
            h.srtt_us,
            h.probes_answered
        );
    }

    #[test]
    fn degraded_on_loss() {
        let mut h = Health::new(cfg());
        let mut t = Instant::now();
        for i in 0..200 {
            let id = h.on_probe_sent(t);
            if i < 20 || i % 4 != 0 {
                h.on_reply(id, Duration::from_millis(10), t + Duration::from_millis(10));
            }
            t += Duration::from_millis(20);
            h.evaluate(t);
        }
        assert_eq!(h.state, State::Degraded, "loss={}", h.loss);
    }

    #[test]
    fn vqueue() {
        let mut q = VQueue::new(8); // 8 kbit/s = 1 byte/ms
        let t = Instant::now();
        assert!((q.delay(t, 1000) - 1.0).abs() < 0.01);
        q.push(1000);
        assert!((q.delay(t, 1000) - 2.0).abs() < 0.01);
    }
}
