//! Tunnel engine shared by both roles.
//!
//! Threads:
//!  * tun reader: scheduler (mode logic), encrypt once, send on link(s)
//!  * socket rx: parse, handshake or decrypt; probes are handled inline,
//!    data/parity are forwarded to the delivery thread
//!  * delivery: FEC recovery, reorder/dedup, tun writer
//!  * timer: probes, link state, handshakes/rekey, FEC flush, status
//!  * metrics: Prometheus text on an HTTP socket (optional)

use crate::config::{Mode, ProbeCfg, Role};
use crate::crypto::{self, Initiator, Keys, Mac1, Session};
use crate::fec;
use crate::link::{Health, RemoteView, State, VQueue};
use crate::reorder::Reorder;
use crate::sys::{self, Tun};
use crate::wire::{self, Inner, MAX_LINKS, Outer, Probe, ProbeReply};
use anyhow::Result;
use crossbeam_channel::{Receiver, Sender, bounded};
use std::net::{SocketAddr, UdpSocket};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant, SystemTime};

static LOG_EPOCH: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();

/// Log to stderr (journald when run as a service). The `+secs` prefix is
/// process-relative so lab runs can correlate events precisely.
pub fn log(name: &str, msg: std::fmt::Arguments) {
    let t = LOG_EPOCH.get_or_init(Instant::now).elapsed().as_secs_f64();
    let wall = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0);
    eprintln!("{wall:.3} +{t:.3}s [{name}] {msg}");
}
macro_rules! info {
    ($s:expr, $($t:tt)*) => { $crate::engine::log(&$s.name, format_args!($($t)*)) };
}

/// re-handshake when nothing authenticated arrived on any link for this long
const STALE_AFTER: Duration = Duration::from_millis(600);
/// handshake retransmit interval
const HS_RETRY: Duration = Duration::from_millis(500);

#[derive(Default)]
pub struct Counters {
    pub tx_pkts: AtomicU64,
    pub tx_bytes: AtomicU64,
    pub rx_pkts: AtomicU64,
    pub rx_bytes: AtomicU64,
    pub probes_tx: AtomicU64,
    pub probes_rx: AtomicU64,
    pub send_errors: AtomicU64,
    pub vq_skips: AtomicU64,
}

pub struct LinkSlot {
    pub id: u8,
    pub name: String,
    pub configured: bool,
    pub iface: Option<String>,
    pub bind_address: Option<std::net::IpAddr>,
    pub role: Mutex<Role>,
    /// client: socket bound to the WAN
    pub sock: RwLock<Option<Arc<UdpSocket>>>,
    pub sock_gen: AtomicU32,
    /// server: client's current address on this link
    pub remote: Mutex<Option<SocketAddr>>,
    /// server: our address the client sends to on this link (reply from it)
    pub local_ip: Mutex<Option<std::net::Ipv4Addr>>,
    pub health: Mutex<Health>,
    pub view: Mutex<RemoteView>,
    pub state: AtomicU8,
    pub srtt_us: AtomicU32,
    pub loss_permille: AtomicU32,
    pub vq: Mutex<VQueue>,
    pub up_kbps: u32,
    pub down_kbps: u32,
    pub next_probe: Mutex<Instant>,
    pub c: Counters,
}

impl LinkSlot {
    fn new(id: u8, probe: &ProbeCfg) -> Self {
        LinkSlot {
            id,
            name: format!("link{id}"),
            configured: false,
            iface: None,
            bind_address: None,
            role: Mutex::new(Role::Active),
            sock: RwLock::new(None),
            sock_gen: AtomicU32::new(0),
            remote: Mutex::new(None),
            local_ip: Mutex::new(None),
            health: Mutex::new(Health::new(probe.clone())),
            view: Mutex::new(RemoteView::default()),
            state: AtomicU8::new(State::Down as u8),
            srtt_us: AtomicU32::new(0),
            loss_permille: AtomicU32::new(0),
            vq: Mutex::new(VQueue::new(0)),
            up_kbps: 0,
            down_kbps: 0,
            next_probe: Mutex::new(Instant::now()),
            c: Counters::default(),
        }
    }
    pub fn st(&self) -> State {
        State::from_u8(self.state.load(Relaxed))
    }
}

#[derive(Default)]
pub struct Stats {
    pub tun_rx: AtomicU64,
    pub tun_tx: AtomicU64,
    pub tun_rx_bytes: AtomicU64,
    pub tun_tx_bytes: AtomicU64,
    pub no_session_drops: AtomicU64,
    pub queue_drops: AtomicU64,
    pub decrypt_fail: AtomicU64,
    pub replay_drops: AtomicU64,
    pub malformed: AtomicU64,
    pub handshakes: AtomicU64,
    pub handshake_rejects: AtomicU64,
    pub fec_groups: AtomicU64,
    pub fec_parity_tx: AtomicU64,
    pub fec_recovered: AtomicU64,
    pub reorder_late: AtomicU64,
    pub reorder_dups: AtomicU64,
    pub reorder_timeouts: AtomicU64,
    pub reorder_inferred: AtomicU64,
    pub reorder_held: AtomicU64,
    pub reorder_timeout_us: AtomicU64,
}

pub struct TxState {
    seq: u64,
    fec: fec::Encoder,
    order: Vec<usize>,
    gk: usize,
    gm: usize,
}

pub struct RxItem {
    hdr: Inner,
    link: usize,
    payload: Vec<u8>,
    at: Instant,
}

pub struct ServerExtra {
    pub allowed: Vec<[u8; 32]>,
    pub allowed_modes: Option<Vec<Mode>>,
    pub last_ts: Mutex<u64>,
    pub hs_bucket: Mutex<(f64, Instant)>,
    pub peer_key: Mutex<Option<[u8; 32]>>,
}

pub struct ClientExtra {
    pub server_pub: [u8; 32],
    pub server_addr: SocketAddr,
    pub pending: Mutex<Option<Initiator>>,
    pub last_ts: Mutex<u64>,
    pub last_hs_attempt: Mutex<Option<Instant>>,
}

pub struct Shared {
    pub name: String,
    pub is_server: bool,
    pub mode: AtomicU8,
    pub fec_k: AtomicU8,
    pub fec_m: AtomicU8,
    pub fec_flush_ms: AtomicU8,
    pub reorder_cfg: crate::config::ReorderCfg,
    pub mtu: usize,
    pub max_queue_s: f64,
    pub links: Vec<LinkSlot>,
    pub cur: RwLock<Option<Arc<Session>>>,
    pub prev: RwLock<Option<Arc<Session>>>,
    pub next: RwLock<Option<Arc<Session>>>,
    pub keys: Keys,
    pub mac1_self: Mac1,
    pub epoch: Instant,
    pub stats: Stats,
    pub server_sock: Option<UdpSocket>,
    pub tx: Mutex<TxState>,
    pub deliver: Sender<RxItem>,
    pub last_auth_rx: Mutex<Option<Instant>>,
    pub probe_cfg: ProbeCfg,
    pub server: Option<ServerExtra>,
    pub client: Option<ClientExtra>,
    pub status_file: Option<PathBuf>,
    /// random per-process id, sent in the handshake
    pub boot_id: u32,
    /// peer's boot id (u64::MAX = unknown); a change => peer restarted
    pub peer_boot: AtomicU64,
    /// bumped on every peer restart; the delivery thread resets its state
    pub rx_epoch: AtomicU64,
    pub started: SystemTime,
    pub running: AtomicBool,
    /// handle used only for TUNSETCARRIER
    pub carrier: Option<Tun>,
    /// carrier currently on (= tunnel usable)
    pub carrier_on: AtomicBool,
    pub carrier_changes: AtomicU64,
}

impl Shared {
    pub fn now_us(&self) -> u32 {
        self.epoch.elapsed().as_micros() as u32
    }
    pub fn mode(&self) -> Mode {
        Mode::from_u8(self.mode.load(Relaxed)).unwrap_or(Mode::Duplicate)
    }

    fn send_link(&self, l: usize, buf: &[u8]) {
        let slot = &self.links[l];
        let r = if let Some(s) = &self.server_sock {
            match *slot.remote.lock().unwrap() {
                Some(a) => sys::send_from(s, buf, a, *slot.local_ip.lock().unwrap()),
                None => return,
            }
        } else {
            match slot.sock.read().unwrap().as_ref() {
                Some(s) => s.send(buf),
                None => return,
            }
        };
        match r {
            Ok(_) => {
                slot.c.tx_pkts.fetch_add(1, Relaxed);
                slot.c.tx_bytes.fetch_add(buf.len() as u64, Relaxed);
            }
            Err(_) => {
                slot.c.send_errors.fetch_add(1, Relaxed);
            }
        }
    }

    fn link_rate_kbps(&self, l: usize) -> u32 {
        let s = &self.links[l];
        if self.is_server {
            s.view.lock().unwrap().down_kbps
        } else {
            s.up_kbps
        }
    }

    fn present(&self, l: usize) -> bool {
        let s = &self.links[l];
        if self.is_server {
            s.remote.lock().unwrap().is_some()
        } else {
            s.configured && s.sock.read().unwrap().is_some()
        }
    }

    /// Links usable for data, best tier first: active UP, active DEGRADED,
    /// standby UP/DEGRADED, then anything present (detection may be wrong;
    /// sending beats blackholing).
    fn eligible(&self) -> Vec<usize> {
        let mut tiers: [Vec<usize>; 4] = Default::default();
        for l in 0..MAX_LINKS {
            if !self.present(l) {
                continue;
            }
            let st = self.links[l].st();
            let standby = *self.links[l].role.lock().unwrap() == Role::Standby;
            let t = match (st, standby) {
                (State::Up, false) => 0,
                (State::Degraded, false) => 1,
                (State::Up | State::Degraded, true) => 2,
                (State::Down, _) => 3,
            };
            tiers[t].push(l);
        }
        // DOWN links only if nothing else at all
        for t in tiers.iter_mut().take(3) {
            if !t.is_empty() {
                return std::mem::take(t);
            }
        }
        std::mem::take(&mut tiers[3])
    }

    /// Links that are not DOWN (DUPLICATE sends a copy on each).
    fn not_down(&self) -> Vec<usize> {
        let v: Vec<usize> = (0..MAX_LINKS)
            .filter(|&l| self.present(l) && self.links[l].st() != State::Down)
            .collect();
        if v.is_empty() {
            (0..MAX_LINKS).filter(|&l| self.present(l)).collect()
        } else {
            v
        }
    }

    fn session(&self) -> Option<Arc<Session>> {
        self.cur.read().unwrap().clone()
    }

    fn find_session(&self, idx: u32) -> Option<(Arc<Session>, u8)> {
        for (which, s) in [(0u8, &self.cur), (1, &self.prev), (2, &self.next)] {
            if let Some(x) = s.read().unwrap().as_ref()
                && x.local_index == idx
            {
                return Some((x.clone(), which));
            }
        }
        None
    }

    /// Earliest-delivery choice among `cands` for a packet of `bytes`.
    fn pick_edpf(&self, cands: &[usize], bytes: usize, now: Instant) -> Option<(usize, f64)> {
        let mut best: Option<(usize, f64, f64)> = None;
        for &l in cands {
            let s = &self.links[l];
            let mut vq = s.vq.lock().unwrap();
            vq.set_kbps(self.link_rate_kbps(l));
            let qd = vq.delay(now, bytes);
            let owd = s.srtt_us.load(Relaxed) as f64 / 2e6;
            let est = qd + owd;
            if best.is_none_or(|b| est < b.1) {
                best = Some((l, est, qd));
            }
        }
        best.map(|b| (b.0, b.2))
    }

    fn vq_push(&self, l: usize, bytes: usize) {
        self.links[l].vq.lock().unwrap().push(bytes);
    }

    // ---------------------------------------------------------------- tx

    /// `buf` layout: [OUTER_HDR][INNER_HDR][ip packet: n bytes][TAG spare]
    pub fn handle_tun_packet(&self, buf: &mut [u8], n: usize) {
        self.stats.tun_rx.fetch_add(1, Relaxed);
        self.stats.tun_rx_bytes.fetch_add(n as u64, Relaxed);
        let Some(sess) = self.session() else {
            self.stats.no_session_drops.fetch_add(1, Relaxed);
            return;
        };
        let now = Instant::now();
        let wire_len = n + wire::OVERHEAD;
        let mode = self.mode();
        let mut tx = self.tx.lock().unwrap();
        match mode {
            Mode::Duplicate => {
                let targets = self.not_down();
                let mut send_to = Vec::with_capacity(targets.len());
                for &l in &targets {
                    let mut vq = self.links[l].vq.lock().unwrap();
                    vq.set_kbps(self.link_rate_kbps(l));
                    if vq.delay(now, wire_len) <= self.max_queue_s {
                        vq.push(wire_len);
                        send_to.push(l);
                    } else {
                        self.links[l].c.vq_skips.fetch_add(1, Relaxed);
                    }
                }
                if send_to.is_empty() {
                    self.stats.queue_drops.fetch_add(1, Relaxed);
                    return;
                }
                let seq = tx.seq;
                tx.seq += 1;
                drop(tx);
                self.seal_send(
                    &sess,
                    buf,
                    n,
                    wire::K_DATA,
                    wire::LINK_ALL,
                    seq,
                    (0, 0, 0),
                    &send_to,
                );
            }
            Mode::BondFailover => {
                let c = self.eligible();
                let Some((l, qd)) = self.pick_edpf(&c, wire_len, now) else {
                    self.stats.no_session_drops.fetch_add(1, Relaxed);
                    return;
                };
                if qd > self.max_queue_s {
                    self.stats.queue_drops.fetch_add(1, Relaxed);
                    return;
                }
                self.vq_push(l, wire_len);
                let seq = tx.seq;
                tx.seq += 1;
                drop(tx);
                self.seal_send(&sess, buf, n, wire::K_DATA, l as u8, seq, (0, 0, 0), &[l]);
            }
            Mode::BondFec => self.fec_tx(&mut tx, &sess, buf, n, now),
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn seal_send(
        &self,
        sess: &Session,
        buf: &mut [u8],
        n: usize,
        kind: u8,
        link: u8,
        seq: u64,
        fec: (u8, u8, u8),
        targets: &[usize],
    ) {
        let h = Inner {
            kind,
            link,
            fec_k: fec.0,
            fec_m: fec.1,
            fec_idx: fec.2,
            seq,
            send_ts: self.now_us(),
        };
        h.write(&mut buf[wire::OUTER_HDR..wire::OUTER_HDR + wire::INNER_HDR]);
        let Ok(len) = sess.seal(buf, wire::INNER_HDR + n) else {
            return;
        };
        for &l in targets {
            self.send_link(l, &buf[..len]);
        }
    }

    fn fec_params(&self, nlinks: usize) -> (usize, usize) {
        let k = self.fec_k.load(Relaxed) as usize;
        let m = self.fec_m.load(Relaxed) as usize;
        if nlinks <= 1 || m == 0 {
            return (1, 0);
        }
        let m_eff = m.min(nlinks - 1);
        let k_eff = k.min(nlinks - m_eff).max(1);
        (k_eff, m_eff)
    }

    fn fec_tx(
        &self,
        tx: &mut std::sync::MutexGuard<TxState>,
        sess: &Session,
        buf: &mut [u8],
        n: usize,
        now: Instant,
    ) {
        let wire_len = n + wire::OVERHEAD;
        if tx.fec.cur.is_none() {
            let links = self.eligible();
            // Place shares by estimated delivery time: data share 0 on the
            // fastest link, parity on the next ones. Saturated links (virtual
            // queue beyond max_queue) are left out of the group entirely.
            let mut est: Vec<(f64, usize)> = links
                .iter()
                .map(|&l| {
                    let mut vq = self.links[l].vq.lock().unwrap();
                    vq.set_kbps(self.link_rate_kbps(l));
                    let qd = vq.delay(now, wire_len);
                    (qd + self.links[l].srtt_us.load(Relaxed) as f64 / 2e6, l)
                })
                .filter(|&(e, l)| {
                    e - self.links[l].srtt_us.load(Relaxed) as f64 / 2e6 <= self.max_queue_s
                })
                .collect();
            if est.is_empty() {
                self.stats.queue_drops.fetch_add(1, Relaxed);
                return;
            }
            est.sort_by(|a, b| a.0.total_cmp(&b.0));
            let order: Vec<usize> = est.into_iter().map(|x| x.1).collect();
            let (k, m) = self.fec_params(order.len());
            if m == 0 {
                let l = order[0];
                self.vq_push(l, wire_len);
                let seq = tx.seq;
                tx.seq += 1;
                self.seal_send(sess, buf, n, wire::K_DATA, l as u8, seq, (0, 0, 0), &[l]);
                return;
            }
            tx.order = order;
            tx.gk = k;
            tx.gm = m;
            self.stats.fec_groups.fetch_add(1, Relaxed);
        }
        let seq = tx.seq;
        tx.seq += 1;
        let idx = tx.fec.cur.as_ref().map_or(0, |g| g.shares.len());
        let l = tx.order[idx];
        let pkt_start = wire::OUTER_HDR + wire::INNER_HDR;
        tx.fec.add(seq, &buf[pkt_start..pkt_start + n], l, now);
        let (gk, gm) = (tx.gk as u8, tx.gm as u8);
        self.vq_push(l, wire_len);
        self.seal_send(
            sess,
            buf,
            n,
            wire::K_DATA,
            l as u8,
            seq,
            (gk, gm, idx as u8),
            &[l],
        );
        if tx.fec.full(tx.gk) {
            self.fec_close(tx, sess);
        }
    }

    fn fec_close(&self, tx: &mut TxState, sess: &Session) {
        let gm = tx.gm;
        let Some((_links, par)) = tx.fec.close(gm) else {
            return;
        };
        for p in par {
            let l = tx.order[p.idx as usize % tx.order.len()];
            let mut buf = vec![0u8; wire::OUTER_HDR + wire::INNER_HDR + p.data.len() + wire::TAG];
            let s = wire::OUTER_HDR + wire::INNER_HDR;
            buf[s..s + p.data.len()].copy_from_slice(&p.data);
            self.vq_push(l, buf.len());
            self.stats.fec_parity_tx.fetch_add(1, Relaxed);
            self.seal_send(
                sess,
                &mut buf,
                p.data.len(),
                wire::K_PARITY,
                l as u8,
                p.seq0,
                (p.k, p.m, p.idx),
                &[l],
            );
        }
    }

    fn fec_flush(&self, now: Instant) {
        let mut tx = self.tx.lock().unwrap();
        if tx.fec.expired(now) {
            if let Some(sess) = self.session() {
                self.fec_close(&mut tx, &sess);
            } else {
                tx.fec.cur = None;
            }
        }
    }

    fn send_inner(&self, sess: &Session, l: usize, kind: u8, body: &[u8]) {
        let mut buf = [0u8; 128];
        let s = wire::OUTER_HDR + wire::INNER_HDR;
        buf[s..s + body.len()].copy_from_slice(body);
        self.seal_send(
            sess,
            &mut buf,
            body.len(),
            kind,
            l as u8,
            0,
            (0, 0, 0),
            &[l],
        );
    }

    // ---------------------------------------------------------------- rx

    pub fn on_datagram(&self, pkt: &mut [u8], from: SocketAddr, link_hint: Option<usize>) {
        let now = Instant::now();
        let Some(o) = wire::parse_outer(pkt) else {
            self.stats.malformed.fetch_add(1, Relaxed);
            return;
        };
        match o {
            Outer::Init {
                sender,
                noise,
                macced,
                mac1,
            } => {
                if self.server.is_some() && self.mac1_self.verify(macced, mac1) {
                    self.on_init(sender, noise, from, now);
                } else {
                    self.stats.handshake_rejects.fetch_add(1, Relaxed);
                }
            }
            Outer::Resp {
                sender,
                receiver,
                noise,
                macced,
                mac1,
            } => {
                if self.client.is_some() && self.mac1_self.verify(macced, mac1) {
                    self.on_resp(sender, receiver, noise, now);
                } else {
                    self.stats.handshake_rejects.fetch_add(1, Relaxed);
                }
            }
            Outer::Data { receiver, counter } => {
                let Some((sess, which)) = self.find_session(receiver) else {
                    self.stats.decrypt_fail.fetch_add(1, Relaxed);
                    return;
                };
                if !sess.replay_check(counter) {
                    self.stats.replay_drops.fetch_add(1, Relaxed);
                    return;
                }
                let Some(pt) = sess.open(counter, pkt) else {
                    self.stats.decrypt_fail.fetch_add(1, Relaxed);
                    return;
                };
                if which == 2 {
                    self.promote_next();
                }
                *self.last_auth_rx.lock().unwrap() = Some(now);
                let Some((hdr, body)) = Inner::parse(pt) else {
                    self.stats.malformed.fetch_add(1, Relaxed);
                    return;
                };
                self.on_inner(&sess, hdr, body, from, link_hint, now);
            }
        }
    }

    fn link_of_addr(&self, from: SocketAddr) -> Option<usize> {
        (0..MAX_LINKS).find(|&l| *self.links[l].remote.lock().unwrap() == Some(from))
    }

    fn on_inner(
        &self,
        sess: &Session,
        hdr: Inner,
        body: &[u8],
        from: SocketAddr,
        link_hint: Option<usize>,
        now: Instant,
    ) {
        let arrival_link = if self.is_server {
            if hdr.kind == wire::K_PROBE && (hdr.link as usize) < MAX_LINKS {
                Some(hdr.link as usize)
            } else {
                self.link_of_addr(from)
            }
        } else {
            link_hint
        };
        if let Some(l) = arrival_link {
            let c = &self.links[l].c;
            c.rx_pkts.fetch_add(1, Relaxed);
            c.rx_bytes
                .fetch_add((body.len() + wire::OVERHEAD) as u64, Relaxed);
        }
        match hdr.kind {
            wire::K_PROBE if self.is_server => {
                let Some(p) = Probe::parse(body) else {
                    self.stats.malformed.fetch_add(1, Relaxed);
                    return;
                };
                let l = hdr.link as usize;
                if l >= MAX_LINKS {
                    return;
                }
                let slot = &self.links[l];
                if let Some(l) = CUR_LOCAL.with(|c| c.get()) {
                    *slot.local_ip.lock().unwrap() = Some(l);
                }
                {
                    let mut r = slot.remote.lock().unwrap();
                    if *r != Some(from) {
                        info!(self, "link {l}: client address now {from}");
                        *r = Some(from);
                    }
                }
                {
                    let mut v = slot.view.lock().unwrap();
                    v.last_probe = Some(now);
                    v.reported = State::from_u8(p.state);
                    v.role = if p.role == 1 {
                        Role::Standby
                    } else {
                        Role::Active
                    };
                    *slot.role.lock().unwrap() = v.role;
                    v.interval_ms = p.interval_ms.max(5);
                    v.dead_misses = p.dead_misses.max(2);
                    v.srtt_us = p.srtt_us;
                    v.loss_permille = p.loss_permille;
                    v.down_kbps = p.down_kbps;
                }
                slot.srtt_us.store(p.srtt_us, Relaxed);
                slot.loss_permille.store(p.loss_permille as u32, Relaxed);
                slot.c.probes_rx.fetch_add(1, Relaxed);
                let mut b = [0u8; wire::PROBE_REPLY_LEN];
                ProbeReply {
                    id: p.id,
                    echo_ts: p.tx_ts,
                }
                .write(&mut b);
                self.send_inner(sess, l, wire::K_PROBE_REPLY, &b);
                slot.c.probes_tx.fetch_add(1, Relaxed);
            }
            wire::K_PROBE_REPLY if !self.is_server => {
                let (Some(l), Some(r)) = (link_hint, ProbeReply::parse(body)) else {
                    return;
                };
                let rtt = Duration::from_micros(self.now_us().wrapping_sub(r.echo_ts) as u64);
                let slot = &self.links[l];
                slot.c.probes_rx.fetch_add(1, Relaxed);
                let mut h = slot.health.lock().unwrap();
                h.on_reply(r.id, rtt, now);
                slot.srtt_us.store(h.srtt_us as u32, Relaxed);
            }
            wire::K_DATA | wire::K_PARITY => {
                let link = arrival_link.unwrap_or(0);
                let _ = self.deliver.try_send(RxItem {
                    hdr,
                    link,
                    payload: body.to_vec(),
                    at: now,
                });
            }
            _ => {}
        }
    }

    fn note_peer_boot(&self, b: u32) {
        let old = self.peer_boot.swap(b as u64, Relaxed);
        if old != u64::MAX && old != b as u64 {
            self.rx_epoch.fetch_add(1, Relaxed);
            info!(
                self,
                "peer restarted (boot id changed): resetting receive state"
            );
        }
    }

    fn promote_next(&self) {
        let mut n = self.next.write().unwrap();
        if let Some(s) = n.take() {
            s.confirmed.store(true, Relaxed);
            let mut c = self.cur.write().unwrap();
            let old = c.replace(s);
            *self.prev.write().unwrap() = old;
            info!(self, "session confirmed, now current");
        }
    }

    fn on_init(&self, sender: u32, noise: &[u8], from: SocketAddr, now: Instant) {
        let srv = self.server.as_ref().unwrap();
        {
            // global token bucket: 50 handshakes/s, burst 20
            let mut b = srv.hs_bucket.lock().unwrap();
            let dt = now.duration_since(b.1).as_secs_f64();
            b.0 = (b.0 + dt * 50.0).min(20.0);
            b.1 = now;
            if b.0 < 1.0 {
                self.stats.handshake_rejects.fetch_add(1, Relaxed);
                return;
            }
            b.0 -= 1.0;
        }
        let (sess, peer, payload, resp) =
            match crypto::respond(&self.keys, sender, noise, self.boot_id) {
                Ok(x) => x,
                Err(_) => {
                    self.stats.handshake_rejects.fetch_add(1, Relaxed);
                    return;
                }
            };
        if !srv.allowed.contains(&peer) {
            info!(
                self,
                "handshake from unknown key {} rejected",
                crypto::b64e(&peer)
            );
            self.stats.handshake_rejects.fetch_add(1, Relaxed);
            return;
        }
        {
            let mut last = srv.last_ts.lock().unwrap();
            if payload.timestamp <= *last {
                self.stats.handshake_rejects.fetch_add(1, Relaxed);
                return; // replayed init (or duplicate copy from another link)
            }
            *last = payload.timestamp;
        }
        let Some(mode) = Mode::from_u8(payload.mode) else {
            return;
        };
        if let Some(am) = &srv.allowed_modes
            && !am.contains(&mode)
        {
            info!(self, "client requested disallowed mode {}", mode.name());
            return;
        }
        if self.mode.swap(payload.mode, Relaxed) != payload.mode {
            info!(self, "mode set to {} by client", mode.name());
        }
        self.fec_k.store(payload.fec_k, Relaxed);
        self.fec_m.store(payload.fec_m, Relaxed);
        self.fec_flush_ms.store(payload.fec_flush_ms, Relaxed);
        self.tx.lock().unwrap().fec.flush = Duration::from_millis(payload.fec_flush_ms as u64);
        *srv.peer_key.lock().unwrap() = Some(peer);
        self.note_peer_boot(payload.boot_id);
        let first = self.cur.read().unwrap().is_none();
        if first {
            *self.cur.write().unwrap() = Some(Arc::new(sess));
        } else {
            *self.next.write().unwrap() = Some(Arc::new(sess));
        }
        self.stats.handshakes.fetch_add(1, Relaxed);
        if let Some(s) = &self.server_sock {
            let _ = sys::send_from(s, &resp, from, CUR_LOCAL.with(|c| c.get()));
        }
        info!(self, "handshake from {from} ok (mode {})", mode.name());
    }

    fn on_resp(&self, sender: u32, receiver: u32, noise: &[u8], now: Instant) {
        let cl = self.client.as_ref().unwrap();
        let ini = {
            let mut p = cl.pending.lock().unwrap();
            match p.as_ref() {
                Some(i) if i.local_index == receiver => p.take().unwrap(),
                _ => return,
            }
        };
        let rtt = now.duration_since(ini.sent_at);
        match ini.finish(sender, noise) {
            Ok((sess, peer_boot)) => {
                self.note_peer_boot(peer_boot);
                let sess = Arc::new(sess);
                let old = self.cur.write().unwrap().replace(sess.clone());
                *self.prev.write().unwrap() = old;
                *self.last_auth_rx.lock().unwrap() = Some(now);
                self.stats.handshakes.fetch_add(1, Relaxed);
                info!(self, "handshake complete in {:?}", rtt);
                // confirm the new session to the server right away
                for l in 0..MAX_LINKS {
                    if self.present(l) {
                        self.send_probe(&sess, l, now);
                    }
                }
            }
            Err(e) => {
                info!(self, "bad handshake response: {e}");
                self.stats.handshake_rejects.fetch_add(1, Relaxed);
            }
        }
    }

    // ------------------------------------------------------------- timer

    fn send_probe(&self, sess: &Session, l: usize, now: Instant) {
        let slot = &self.links[l];
        let mut h = slot.health.lock().unwrap();
        let id = h.on_probe_sent(now);
        let p = Probe {
            id,
            tx_ts: self.now_us(),
            interval_ms: h.cfg.interval_ms,
            state: h.state as u8,
            role: (*slot.role.lock().unwrap() == Role::Standby) as u8,
            srtt_us: h.srtt_us as u32,
            loss_permille: (h.loss * 1000.0) as u16,
            dead_misses: h.cfg.dead_misses,
            _r: 0,
            down_kbps: slot.down_kbps,
        };
        drop(h);
        let mut b = [0u8; wire::PROBE_LEN];
        p.write(&mut b);
        self.send_inner(sess, l, wire::K_PROBE, &b);
        slot.c.probes_tx.fetch_add(1, Relaxed);
    }

    fn client_handshake(&self, now: Instant) {
        let cl = self.client.as_ref().unwrap();
        let cur = self.session();
        let stale = self
            .last_auth_rx
            .lock()
            .unwrap()
            .is_none_or(|t| now.duration_since(t) > STALE_AFTER);
        let need = match &cur {
            None => true,
            // no authenticated packet on ANY link for STALE_AFTER: the
            // server probably lost our session (restart) -> re-handshake
            Some(s) => s.needs_rekey() || (stale && s.born.elapsed() > STALE_AFTER),
        };
        if !need {
            return;
        }
        {
            let la = cl.last_hs_attempt.lock().unwrap();
            if la.is_some_and(|t| now.duration_since(t) < HS_RETRY) {
                return;
            }
        }
        if cur.as_ref().is_some_and(|s| s.expired()) {
            *self.cur.write().unwrap() = None;
        }
        let ts = {
            let mut last = cl.last_ts.lock().unwrap();
            let wall = SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos() as u64;
            *last = wall.max(*last + 1);
            *last
        };
        let pl = wire::InitPayload {
            timestamp: ts,
            mode: self.mode.load(Relaxed),
            fec_k: self.fec_k.load(Relaxed),
            fec_m: self.fec_m.load(Relaxed),
            version: wire::PROTO_VERSION,
            fec_flush_ms: self.fec_flush_ms.load(Relaxed),
            boot_id: self.boot_id,
        };
        match Initiator::start(&self.keys, &cl.server_pub, &pl) {
            Ok((ini, msg)) => {
                *cl.pending.lock().unwrap() = Some(ini);
                *cl.last_hs_attempt.lock().unwrap() = Some(now);
                // same bytes on every link: first to arrive wins, the
                // copies are rejected by the timestamp check
                for l in 0..MAX_LINKS {
                    if let Some(s) = self.links[l].sock.read().unwrap().as_ref() {
                        let _ = s.send(&msg);
                    }
                }
            }
            Err(e) => info!(self, "handshake init failed: {e}"),
        }
    }

    /// The tunnel is usable when a session exists, something authenticated
    /// arrived recently and (client side) at least one link is not DOWN.
    pub fn tunnel_usable(&self, now: Instant) -> bool {
        if self.session().is_none() {
            return false;
        }
        let fresh = self
            .last_auth_rx
            .lock()
            .unwrap()
            .is_some_and(|t| now.duration_since(t) <= STALE_AFTER);
        let links_ok = self.is_server
            || (0..MAX_LINKS)
                .any(|l| self.links[l].configured && self.links[l].st() != State::Down);
        fresh && links_ok
    }

    /// Drive the tun carrier from tunnel health so the kernel's policy
    /// routing can fall back to plain WAN load balancing (see sys::Tun).
    fn update_carrier(&self, now: Instant) {
        let usable = self.tunnel_usable(now);
        if self.carrier_on.load(Relaxed) != usable {
            if let Some(t) = &self.carrier {
                match t.set_carrier(usable) {
                    Ok(()) => {
                        self.carrier_on.store(usable, Relaxed);
                        self.carrier_changes.fetch_add(1, Relaxed);
                        info!(
                            self,
                            "tunnel {} (tun carrier {})",
                            if usable {
                                "usable"
                            } else {
                                "unusable: falling back"
                            },
                            if usable { "on" } else { "off" }
                        );
                    }
                    Err(e) => info!(self, "TUNSETCARRIER failed: {e}"),
                }
            } else {
                self.carrier_on.store(usable, Relaxed);
            }
        }
    }

    pub fn timer_tick(&self, now: Instant) {
        self.update_carrier(now);
        if self.client.is_some() {
            self.client_handshake(now);
            if let Some(sess) = self.session() {
                for l in 0..MAX_LINKS {
                    if !self.present(l) {
                        continue;
                    }
                    let due = {
                        let mut np = self.links[l].next_probe.lock().unwrap();
                        if now >= *np {
                            let iv = self.links[l].health.lock().unwrap().interval();
                            *np = (*np + iv).max(now);
                            true
                        } else {
                            false
                        }
                    };
                    if due {
                        self.send_probe(&sess, l, now);
                    }
                }
            }
            for l in 0..MAX_LINKS {
                let slot = &self.links[l];
                if !slot.configured {
                    continue;
                }
                let mut h = slot.health.lock().unwrap();
                if h.evaluate(now) {
                    info!(
                        self,
                        "link {} ({}) -> {} (srtt {:.1} ms, loss {:.1}%)",
                        l,
                        slot.name,
                        h.state.name(),
                        h.srtt_us / 1000.0,
                        h.loss * 100.0
                    );
                }
                slot.state.store(h.state as u8, Relaxed);
                slot.loss_permille.store((h.loss * 1000.0) as u32, Relaxed);
            }
        } else {
            for l in 0..MAX_LINKS {
                let slot = &self.links[l];
                let st = slot.view.lock().unwrap().state(now);
                let old = slot.state.swap(st as u8, Relaxed);
                if old != st as u8 && slot.remote.lock().unwrap().is_some() {
                    info!(self, "link {} -> {}", l, st.name());
                }
            }
            let mut p = self.prev.write().unwrap();
            if p.as_ref().is_some_and(|s| s.expired()) {
                *p = None;
            }
        }
        self.fec_flush(now);
    }

    // ------------------------------------------------------------ status

    pub fn status_json(&self) -> serde_json::Value {
        let s = &self.stats;
        let links: Vec<serde_json::Value> = (0..MAX_LINKS)
            .filter(|&l| self.links[l].configured || self.links[l].remote.lock().unwrap().is_some())
            .map(|l| {
                let x = &self.links[l];
                let h = x.health.lock().unwrap();
                serde_json::json!({
                    "id": l, "name": x.name, "interface": x.iface,
                    "state": x.st().name(),
                    "role": if *x.role.lock().unwrap() == Role::Standby {"standby"} else {"active"},
                    "srtt_ms": x.srtt_us.load(Relaxed) as f64 / 1000.0,
                    "rttvar_ms": h.rttvar_us / 1000.0,
                    "loss_pct": x.loss_permille.load(Relaxed) as f64 / 10.0,
                    "transitions": h.transitions,
                    "tx_packets": x.c.tx_pkts.load(Relaxed), "tx_bytes": x.c.tx_bytes.load(Relaxed),
                    "rx_packets": x.c.rx_pkts.load(Relaxed), "rx_bytes": x.c.rx_bytes.load(Relaxed),
                    "probes_tx": x.c.probes_tx.load(Relaxed), "probes_rx": x.c.probes_rx.load(Relaxed),
                    "send_errors": x.c.send_errors.load(Relaxed), "queue_skips": x.c.vq_skips.load(Relaxed),
                    "remote": x.remote.lock().unwrap().map(|a| a.to_string()),
                })
            })
            .collect();
        let sess = self.session();
        serde_json::json!({
            "instance": self.name,
            "role": if self.is_server {"server"} else {"client"},
            "mode": self.mode().name(),
            "fec": {"k": self.fec_k.load(Relaxed), "m": self.fec_m.load(Relaxed)},
            "session": sess.as_ref().map(|s| serde_json::json!({"age_s": s.born.elapsed().as_secs()})),
            "uptime_s": self.epoch.elapsed().as_secs(),
            "tunnel_usable": self.carrier_on.load(Relaxed),
            "carrier_changes": self.carrier_changes.load(Relaxed),
            "tun": {"rx_packets": s.tun_rx.load(Relaxed), "tx_packets": s.tun_tx.load(Relaxed),
                    "rx_bytes": s.tun_rx_bytes.load(Relaxed), "tx_bytes": s.tun_tx_bytes.load(Relaxed)},
            "drops": {"no_session": s.no_session_drops.load(Relaxed), "queue": s.queue_drops.load(Relaxed),
                      "decrypt": s.decrypt_fail.load(Relaxed), "replay_or_dup": s.replay_drops.load(Relaxed),
                      "malformed": s.malformed.load(Relaxed)},
            "handshakes": s.handshakes.load(Relaxed), "handshake_rejects": s.handshake_rejects.load(Relaxed),
            "fec_stats": {"groups": s.fec_groups.load(Relaxed), "parity_tx": s.fec_parity_tx.load(Relaxed),
                    "recovered": s.fec_recovered.load(Relaxed)},
            "reorder": {"late": s.reorder_late.load(Relaxed), "dups": s.reorder_dups.load(Relaxed),
                        "timeouts": s.reorder_timeouts.load(Relaxed), "inferred_loss": s.reorder_inferred.load(Relaxed),
                        "held": s.reorder_held.load(Relaxed),
                        "timeout_ms": s.reorder_timeout_us.load(Relaxed) as f64 / 1000.0},
            "links": links,
        })
    }

    pub fn prometheus(&self) -> String {
        use std::fmt::Write;
        let j = self.status_json();
        let inst = &self.name;
        let mut o = String::new();
        let s = &self.stats;
        let g = |o: &mut String, n: &str, v: f64| {
            let _ = writeln!(o, "cygnus_{n}{{instance=\"{inst}\"}} {v}");
        };
        g(&mut o, "up", 1.0);
        g(
            &mut o,
            "session_established",
            self.session().is_some() as u8 as f64,
        );
        g(
            &mut o,
            "tun_rx_packets_total",
            s.tun_rx.load(Relaxed) as f64,
        );
        g(
            &mut o,
            "tun_tx_packets_total",
            s.tun_tx.load(Relaxed) as f64,
        );
        g(
            &mut o,
            "tun_rx_bytes_total",
            s.tun_rx_bytes.load(Relaxed) as f64,
        );
        g(
            &mut o,
            "tun_tx_bytes_total",
            s.tun_tx_bytes.load(Relaxed) as f64,
        );
        g(
            &mut o,
            "queue_drops_total",
            s.queue_drops.load(Relaxed) as f64,
        );
        g(
            &mut o,
            "decrypt_failures_total",
            s.decrypt_fail.load(Relaxed) as f64,
        );
        g(
            &mut o,
            "replay_drops_total",
            s.replay_drops.load(Relaxed) as f64,
        );
        g(&mut o, "malformed_total", s.malformed.load(Relaxed) as f64);
        g(
            &mut o,
            "handshakes_total",
            s.handshakes.load(Relaxed) as f64,
        );
        g(
            &mut o,
            "handshake_rejects_total",
            s.handshake_rejects.load(Relaxed) as f64,
        );
        g(
            &mut o,
            "fec_recovered_total",
            s.fec_recovered.load(Relaxed) as f64,
        );
        g(
            &mut o,
            "fec_parity_tx_total",
            s.fec_parity_tx.load(Relaxed) as f64,
        );
        g(
            &mut o,
            "reorder_late_total",
            s.reorder_late.load(Relaxed) as f64,
        );
        g(
            &mut o,
            "reorder_timeouts_total",
            s.reorder_timeouts.load(Relaxed) as f64,
        );
        g(
            &mut o,
            "reorder_timeout_seconds",
            s.reorder_timeout_us.load(Relaxed) as f64 / 1e6,
        );
        if let Some(ls) = j["links"].as_array() {
            for l in ls {
                let ln = l["name"].as_str().unwrap_or("");
                let st = l["state"].as_str().unwrap_or("");
                for (k, v) in [
                    ("link_up", (st == "up") as u8 as f64),
                    ("link_degraded", (st == "degraded") as u8 as f64),
                    (
                        "link_rtt_seconds",
                        l["srtt_ms"].as_f64().unwrap_or(0.0) / 1000.0,
                    ),
                    (
                        "link_loss_ratio",
                        l["loss_pct"].as_f64().unwrap_or(0.0) / 100.0,
                    ),
                    ("link_tx_bytes_total", l["tx_bytes"].as_f64().unwrap_or(0.0)),
                    ("link_rx_bytes_total", l["rx_bytes"].as_f64().unwrap_or(0.0)),
                    (
                        "link_tx_packets_total",
                        l["tx_packets"].as_f64().unwrap_or(0.0),
                    ),
                    (
                        "link_rx_packets_total",
                        l["rx_packets"].as_f64().unwrap_or(0.0),
                    ),
                    (
                        "link_transitions_total",
                        l["transitions"].as_f64().unwrap_or(0.0),
                    ),
                ] {
                    let _ = writeln!(
                        o,
                        "cygnus_{k}{{instance=\"{inst}\",link=\"{ln}\",link_id=\"{}\"}} {v}",
                        l["id"]
                    );
                }
            }
        }
        o
    }

    fn write_status(&self) {
        if let Some(p) = &self.status_file {
            let tmp = p.with_extension("tmp");
            if std::fs::write(&tmp, self.status_json().to_string()).is_ok() {
                let _ = std::fs::rename(&tmp, p);
            }
        }
    }
}

// --------------------------------------------------------------- threads

fn delivery_thread(sh: Arc<Shared>, rx: Receiver<RxItem>, mut tun: Tun) {
    let mode = sh.mode();
    let en = sh.reorder_cfg.enabled.unwrap_or(mode != Mode::Duplicate);
    let mut ro = Reorder::new(en, sh.reorder_cfg.min_ms, sh.reorder_cfg.max_ms, sh.epoch);
    let mut fd = fec::Decoder::new();
    let mut last_expire = Instant::now();
    let mut last_mode = 255u8;
    let mut last_resets = 0u64;
    let mut epoch = sh.rx_epoch.load(Relaxed);
    loop {
        let e = sh.rx_epoch.load(Relaxed);
        if e != epoch {
            epoch = e;
            ro = Reorder::new(
                ro.enabled,
                sh.reorder_cfg.min_ms,
                sh.reorder_cfg.max_ms,
                sh.epoch,
            );
            last_mode = 255; // re-apply mode settings
            last_resets = 0;
            fd = fec::Decoder::new();
        }
        let m = sh.mode.load(Relaxed);
        if m != last_mode {
            last_mode = m;
            let mode = sh.mode();
            ro.enabled = sh.reorder_cfg.enabled.unwrap_or(mode != Mode::Duplicate);
            ro.early_loss = mode != Mode::BondFec;
            ro.extra = if mode == Mode::BondFec {
                Duration::from_millis(sh.fec_flush_ms.load(Relaxed) as u64 + 2)
            } else {
                Duration::ZERO
            };
        }
        let item = rx.recv_timeout(Duration::from_millis(1));
        let now = Instant::now();
        let mut out = |p: &[u8]| {
            if tun.write(p).is_ok() {
                sh.stats.tun_tx.fetch_add(1, Relaxed);
                sh.stats.tun_tx_bytes.fetch_add(p.len() as u64, Relaxed);
            }
        };
        match item {
            Ok(it) => {
                let h = it.hdr;
                if h.kind == wire::K_DATA {
                    ro.observe(it.link, h.seq, h.send_ts, it.at);
                    if h.fec_k > 0 {
                        fd.add_data(h.seq, h.fec_idx, h.fec_k, h.fec_m, &it.payload, it.at);
                    }
                    ro.push(h.seq, it.payload, now, &mut out);
                } else if h.kind == wire::K_PARITY {
                    for (seq, p) in
                        fd.add_parity(h.seq, h.fec_idx, h.fec_k, h.fec_m, &it.payload, it.at)
                    {
                        ro.push(seq, p, now, &mut out);
                    }
                }
            }
            Err(crossbeam_channel::RecvTimeoutError::Timeout) => {}
            Err(_) => return,
        }
        ro.tick(now, &mut out);
        if ro.resets != last_resets {
            // peer restarted: its FEC group ids restart too
            last_resets = ro.resets;
            fd = fec::Decoder::new();
            log(
                &sh.name,
                format_args!("peer sequence reset (peer restarted?)"),
            );
        }
        if now.duration_since(last_expire) > Duration::from_millis(100) {
            last_expire = now;
            fd.expire(now, Duration::from_secs(2));
            let s = &sh.stats;
            s.fec_recovered.store(fd.recovered, Relaxed);
            s.reorder_late.store(ro.late, Relaxed);
            s.reorder_dups.store(ro.dups, Relaxed);
            s.reorder_timeouts.store(ro.gaps_timeout, Relaxed);
            s.reorder_inferred.store(ro.gaps_inferred, Relaxed);
            s.reorder_held.store(ro.held() as u64, Relaxed);
            s.reorder_timeout_us
                .store(ro.timeout.as_micros() as u64, Relaxed);
        }
    }
}

fn tun_thread(sh: Arc<Shared>, mut tun: Tun) {
    let mut buf = vec![0u8; wire::OUTER_HDR + wire::INNER_HDR + 65536 + wire::TAG];
    let off = wire::OUTER_HDR + wire::INNER_HDR;
    loop {
        match tun.read(&mut buf[off..off + 65535]) {
            Ok(0) => continue,
            Ok(n) => {
                if n > sh.mtu {
                    sh.stats.queue_drops.fetch_add(1, Relaxed);
                    continue;
                }
                sh.handle_tun_packet(&mut buf, n);
            }
            Err(e) => {
                log(&sh.name, format_args!("tun read: {e}"));
                std::thread::sleep(Duration::from_millis(100));
            }
        }
    }
}

fn client_rx_thread(sh: Arc<Shared>, l: usize, sock: Arc<UdpSocket>, generation: u32) {
    let mut buf = vec![0u8; 65536];
    let _ = sock.set_read_timeout(Some(Duration::from_millis(500)));
    let from = sock
        .peer_addr()
        .unwrap_or_else(|_| "0.0.0.0:0".parse().unwrap());
    loop {
        if sh.links[l].sock_gen.load(Relaxed) != generation {
            return;
        }
        match sock.recv(&mut buf) {
            Ok(n) => sh.on_datagram(&mut buf[..n], from, Some(l)),
            Err(e)
                if e.kind() == std::io::ErrorKind::WouldBlock
                    || e.kind() == std::io::ErrorKind::TimedOut => {}
            Err(_) => std::thread::sleep(Duration::from_millis(20)),
        }
    }
}

thread_local! {
    /// server rx thread: local address the current datagram was sent to
    static CUR_LOCAL: std::cell::Cell<Option<std::net::Ipv4Addr>> = const { std::cell::Cell::new(None) };
}

fn server_rx_thread(sh: Arc<Shared>, sock: UdpSocket) {
    let mut buf = vec![0u8; 65536];
    if let Err(e) = sys::enable_pktinfo(&sock) {
        log(
            &sh.name,
            format_args!("IP_PKTINFO unavailable ({e}); replies use the routing source address"),
        );
    }
    loop {
        match sys::recv_with_dst(&sock, &mut buf) {
            Ok((n, from, dst)) => {
                CUR_LOCAL.with(|c| c.set(dst));
                sh.on_datagram(&mut buf[..n], from, None)
            }
            Err(_) => std::thread::sleep(Duration::from_millis(1)),
        }
    }
}

fn open_link_socket(sh: &Arc<Shared>, l: usize) -> bool {
    let slot = &sh.links[l];
    let cl = sh.client.as_ref().unwrap();
    match sys::link_socket(slot.iface.as_deref(), slot.bind_address, cl.server_addr) {
        Ok(s) => {
            let s = Arc::new(s);
            let generation = slot.sock_gen.fetch_add(1, Relaxed) + 1;
            *slot.sock.write().unwrap() = Some(s.clone());
            let sh2 = sh.clone();
            std::thread::Builder::new()
                .name(format!("rx-{l}"))
                .spawn(move || client_rx_thread(sh2, l, s, generation))
                .unwrap();
            log(
                &sh.name,
                format_args!("link {l} ({}) socket bound to {:?}", slot.name, slot.iface),
            );
            true
        }
        Err(e) => {
            log(&sh.name, format_args!("link {l} ({}): {e:#}", slot.name));
            false
        }
    }
}

fn timer_thread(sh: Arc<Shared>) {
    let mut last_status = Instant::now();
    let mut last_sock_retry = Instant::now();
    let wd = sys::watchdog_interval();
    let mut last_wd = Instant::now();
    loop {
        let now = Instant::now();
        sh.timer_tick(now);
        // the watchdog proves the control loop is alive; a wedged daemon is
        // killed and restarted by systemd (WatchdogSec= in the unit)
        if wd.is_some_and(|w| now.duration_since(last_wd) >= w) {
            last_wd = now;
            let up = (0..MAX_LINKS)
                .filter(|&l| sh.links[l].st() != State::Down)
                .count();
            sys::sd_notify(&format!(
                "WATCHDOG=1\nSTATUS=mode={} session={} links_up={up}",
                sh.mode().name(),
                if sh.session().is_some() { "up" } else { "down" }
            ));
        }
        if sh.client.is_some() && now.duration_since(last_sock_retry) > Duration::from_secs(1) {
            last_sock_retry = now;
            for l in 0..MAX_LINKS {
                let slot = &sh.links[l];
                if !slot.configured {
                    continue;
                }
                // (re)create sockets that are missing, keep failing (e.g. WAN
                // interface recreated with a new ifindex), or whose source
                // address is no longer on the interface. A connected UDP
                // socket fixes its source at connect(): created before DHCP
                // finished (every boot) or kept across a WAN renumbering
                // (CGNAT, DHCP), it would send from a dead address forever.
                let failing = slot.c.send_errors.swap(0, Relaxed) > 50;
                let stale = match (slot.sock.read().unwrap().as_ref(), slot.iface.as_deref()) {
                    (Some(s), Some(ifn)) if slot.bind_address.is_none() => {
                        let addrs = sys::iface_addrs(ifn);
                        match s.local_addr() {
                            Ok(a) if !addrs.is_empty() && !addrs.contains(&a.ip()) => {
                                log(
                                    &sh.name,
                                    format_args!(
                                        "link {l} ({}): source {} not on {ifn} (now {:?}), rebinding",
                                        slot.name,
                                        a.ip(),
                                        addrs
                                    ),
                                );
                                true
                            }
                            _ => false,
                        }
                    }
                    _ => false,
                };
                if slot.sock.read().unwrap().is_none() || failing || stale {
                    open_link_socket(&sh, l);
                }
            }
        }
        if now.duration_since(last_status) > Duration::from_secs(1) {
            last_status = now;
            sh.write_status();
        }
        std::thread::sleep(Duration::from_millis(1));
    }
}

fn metrics_thread(sh: Arc<Shared>, addr: String) {
    use std::io::{Read, Write};
    let l = match std::net::TcpListener::bind(&addr) {
        Ok(l) => l,
        Err(e) => {
            log(&sh.name, format_args!("metrics bind {addr}: {e}"));
            return;
        }
    };
    log(&sh.name, format_args!("metrics on http://{addr}/metrics"));
    for c in l.incoming().flatten() {
        let mut c = c;
        let _ = c.set_read_timeout(Some(Duration::from_secs(2)));
        let mut req = [0u8; 1024];
        let n = c.read(&mut req).unwrap_or(0);
        let r = String::from_utf8_lossy(&req[..n]);
        let (ctype, body) = if r.starts_with("GET /status") {
            ("application/json", sh.status_json().to_string())
        } else {
            ("text/plain; version=0.0.4", sh.prometheus())
        };
        let _ = write!(
            c,
            "HTTP/1.0 200 OK\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        );
    }
}

pub struct Built {
    pub shared: Arc<Shared>,
    pub rx: Receiver<RxItem>,
    pub tun: Tun,
    pub metrics: Option<String>,
    pub server_sock: Option<UdpSocket>,
}

pub fn run(b: Built) -> Result<()> {
    let sh = b.shared;
    log(
        &sh.name,
        format_args!(
            "starting {} mode={} uid={} CapEff={}",
            if sh.is_server { "server" } else { "client" },
            sh.mode().name(),
            unsafe { libc::getuid() },
            sys::cap_eff()
        ),
    );
    if sh.client.is_some() {
        for l in 0..MAX_LINKS {
            if sh.links[l].configured {
                open_link_socket(&sh, l);
            }
        }
    }
    if let Some(s) = b.server_sock {
        let sh2 = sh.clone();
        std::thread::Builder::new()
            .name("rx".into())
            .spawn(move || server_rx_thread(sh2, s))?;
    }
    let t2 = b.tun.try_clone()?;
    {
        let sh2 = sh.clone();
        let rx = b.rx;
        std::thread::Builder::new()
            .name("deliver".into())
            .spawn(move || delivery_thread(sh2, rx, t2))?;
    }
    {
        let sh2 = sh.clone();
        std::thread::Builder::new()
            .name("timer".into())
            .spawn(move || timer_thread(sh2))?;
    }
    if let Some(a) = b.metrics {
        let sh2 = sh.clone();
        std::thread::Builder::new()
            .name("metrics".into())
            .spawn(move || metrics_thread(sh2, a))?;
    }
    sys::sd_notify("READY=1");
    let tun = b.tun;
    tun_thread(sh, tun);
    Ok(())
}

fn read_psk(p: &Option<PathBuf>) -> Result<[u8; 32]> {
    Ok(match p {
        Some(p) => crate::config::read_key_file(p)?,
        None => [0u8; 32],
    })
}

#[allow(clippy::too_many_arguments)]
fn base_shared(
    name: &str,
    is_server: bool,
    mode: Mode,
    fec: &crate::config::FecCfg,
    reorder: crate::config::ReorderCfg,
    mtu: u16,
    max_queue_ms: u32,
    keys: Keys,
    probe: ProbeCfg,
    status_file: Option<PathBuf>,
    tx_chan: Sender<RxItem>,
) -> Shared {
    let mac1_self = Mac1::for_pubkey(&keys.static_public);
    Shared {
        name: name.to_string(),
        is_server,
        mode: AtomicU8::new(mode.to_u8()),
        fec_k: AtomicU8::new(fec.k),
        fec_m: AtomicU8::new(fec.m),
        fec_flush_ms: AtomicU8::new(fec.flush_ms),
        reorder_cfg: reorder,
        mtu: mtu as usize,
        max_queue_s: max_queue_ms as f64 / 1000.0,
        links: (0..MAX_LINKS as u8)
            .map(|i| LinkSlot::new(i, &probe))
            .collect(),
        cur: RwLock::new(None),
        prev: RwLock::new(None),
        next: RwLock::new(None),
        keys,
        mac1_self,
        epoch: Instant::now(),
        stats: Stats::default(),
        server_sock: None,
        tx: Mutex::new(TxState {
            seq: 1,
            fec: fec::Encoder::new(
                fec.k as usize,
                fec.m as usize,
                Duration::from_millis(fec.flush_ms as u64),
            ),
            order: Vec::new(),
            gk: 1,
            gm: 0,
        }),
        deliver: tx_chan,
        last_auth_rx: Mutex::new(None),
        probe_cfg: probe,
        server: None,
        client: None,
        status_file,
        boot_id: crypto::random_u32(),
        peer_boot: AtomicU64::new(u64::MAX),
        rx_epoch: AtomicU64::new(0),
        started: SystemTime::now(),
        running: AtomicBool::new(true),
        carrier: None,
        carrier_on: AtomicBool::new(false),
        carrier_changes: AtomicU64::new(0),
    }
}

pub fn build_client(c: &crate::config::ClientConfig) -> Result<Built> {
    use std::net::ToSocketAddrs;
    let private = crate::config::read_key_file(&c.private_key_file)?;
    let keys = Keys {
        static_private: private,
        static_public: crypto::public_from_private(&private)?,
        psk: read_psk(&c.psk_file)?,
    };
    let server_addr = c
        .server
        .to_socket_addrs()?
        .next()
        .ok_or_else(|| anyhow::anyhow!("cannot resolve {}", c.server))?;
    let tun = Tun::open(&c.tun)?;
    // no tunnel yet: keep carrier off so routing falls back until it's up
    let _ = tun.set_carrier(false);
    let carrier = tun.try_clone()?;
    let (txc, rxc) = bounded(16384);
    let mut sh = base_shared(
        &c.name,
        false,
        c.mode,
        &c.fec,
        c.reorder.clone(),
        c.mtu,
        c.max_queue_ms,
        keys,
        c.probe.clone(),
        c.status_file.clone(),
        txc,
    );
    for lc in &c.links {
        let s = &mut sh.links[lc.id as usize];
        s.configured = true;
        s.name = lc.name.clone();
        s.iface = lc.interface.clone();
        s.bind_address = lc.bind_address;
        s.up_kbps = lc.up_kbps;
        s.down_kbps = lc.down_kbps;
        *s.role.lock().unwrap() = lc.role;
        if let Some(iv) = lc.probe_interval_ms {
            let mut pc = c.probe.clone();
            pc.interval_ms = iv.max(5);
            *s.health.lock().unwrap() = Health::new(pc);
        }
    }
    sh.carrier = Some(carrier);
    sh.client = Some(ClientExtra {
        server_pub: crypto::b64d(&c.server_public_key)?,
        server_addr,
        pending: Mutex::new(None),
        last_ts: Mutex::new(0),
        last_hs_attempt: Mutex::new(None),
    });
    Ok(Built {
        shared: Arc::new(sh),
        rx: rxc,
        tun,
        metrics: c.metrics_listen.clone(),
        server_sock: None,
    })
}

pub fn build_server(c: &crate::config::ServerConfig) -> Result<Built> {
    let private = crate::config::read_key_file(&c.private_key_file)?;
    let keys = Keys {
        static_private: private,
        static_public: crypto::public_from_private(&private)?,
        psk: read_psk(&c.psk_file)?,
    };
    let listen: SocketAddr = c.listen.parse()?;
    let sock = sys::server_socket(listen)?;
    let tun = Tun::open(&c.tun)?;
    // no tunnel yet: keep carrier off so routing falls back until it's up
    let _ = tun.set_carrier(false);
    let carrier = tun.try_clone()?;
    let (txc, rxc) = bounded(16384);
    let mut sh = base_shared(
        &c.name,
        true,
        Mode::Duplicate,
        &crate::config::FecCfg::default(),
        c.reorder.clone(),
        c.mtu,
        c.max_queue_ms,
        keys,
        ProbeCfg::default(),
        c.status_file.clone(),
        txc,
    );
    let allowed = c
        .client_public_keys
        .iter()
        .map(|k| crypto::b64d(k))
        .collect::<Result<Vec<_>>>()?;
    sh.carrier = Some(carrier);
    sh.server = Some(ServerExtra {
        allowed,
        allowed_modes: c.allowed_modes.clone(),
        last_ts: Mutex::new(0),
        hs_bucket: Mutex::new((20.0, Instant::now())),
        peer_key: Mutex::new(None),
    });
    sh.server_sock = Some(sock.try_clone()?);
    Ok(Built {
        shared: Arc::new(sh),
        rx: rxc,
        tun,
        metrics: c.metrics_listen.clone(),
        server_sock: Some(sock),
    })
}
