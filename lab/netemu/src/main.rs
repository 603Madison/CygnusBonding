//! netemu: bridge two interfaces at L2 with per-direction delay, jitter,
//! loss, rate limit and hard outage. A stand-in for `tc netem` on kernels
//! built without sch_netem (e.g. this CI sandbox). The lab harness prefers
//! real netem when it's available (`lab/lab.sh` auto-detects).
//!
//!   netemu bridge <ifA> <ifB> <control.sock>
//!   netemu ctl <control.sock> [dir=ab|ba|both] [delay=ms] [jitter=ms]
//!          [loss=pct] [rate=kbit] [limit=ms] [down|up]
//!   netemu ctl <control.sock> show
//!
//! Direction "ab" = frames received on ifA and sent out of ifB.
//! Jitter is uniform in [-jitter, +jitter] and never reorders (FIFO), like
//! netem combined with a rate limit. `limit` caps the queue (tail drop).

use std::collections::VecDeque;
use std::os::unix::net::UnixDatagram;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

#[derive(Clone, Copy, Debug)]
struct Params {
    delay_us: u64,
    jitter_us: u64,
    loss_ppm: u32,
    rate_kbit: u64, // 0 = unlimited
    limit_us: u64,
    down: bool,
}
impl Default for Params {
    fn default() -> Self {
        Params { delay_us: 0, jitter_us: 0, loss_ppm: 0, rate_kbit: 0, limit_us: 200_000, down: false }
    }
}

struct Dir {
    p: Mutex<Params>,
    q: Mutex<(VecDeque<(Instant, Vec<u8>)>, Instant /*last release*/, Instant /*wire free*/)>,
    cv: Condvar,
    rx: AtomicU64,
    tx: AtomicU64,
    drop_loss: AtomicU64,
    drop_down: AtomicU64,
    drop_queue: AtomicU64,
}

fn ifindex(name: &str) -> i32 {
    let c = std::ffi::CString::new(name).unwrap();
    let i = unsafe { libc::if_nametoindex(c.as_ptr()) };
    if i == 0 {
        eprintln!("no such interface {name}");
        std::process::exit(1);
    }
    i as i32
}

fn packet_socket(ifname: &str) -> i32 {
    let proto = (libc::ETH_P_ALL as u16).to_be() as i32;
    let fd = unsafe { libc::socket(libc::AF_PACKET, libc::SOCK_RAW, proto) };
    assert!(fd >= 0, "socket: {}", std::io::Error::last_os_error());
    let mut sll: libc::sockaddr_ll = unsafe { std::mem::zeroed() };
    sll.sll_family = libc::AF_PACKET as u16;
    sll.sll_protocol = proto as u16;
    sll.sll_ifindex = ifindex(ifname);
    let r = unsafe {
        libc::bind(fd, &sll as *const _ as *const libc::sockaddr, std::mem::size_of::<libc::sockaddr_ll>() as u32)
    };
    assert!(r == 0, "bind: {}", std::io::Error::last_os_error());
    let one: i32 = 1;
    // don't see frames we transmit ourselves (Linux >= 4.20)
    unsafe {
        libc::setsockopt(fd, libc::SOL_PACKET, 23 /*PACKET_IGNORE_OUTGOING*/, &one as *const _ as *const _, 4);
        let sz: i32 = 8 << 20;
        libc::setsockopt(fd, libc::SOL_SOCKET, libc::SO_RCVBUF, &sz as *const _ as *const _, 4);
        libc::setsockopt(fd, libc::SOL_SOCKET, libc::SO_SNDBUF, &sz as *const _ as *const _, 4);
    }
    fd
}

struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
}

fn reader(fd: i32, d: Arc<Dir>, seed: u64) {
    let mut rng = Rng(seed | 1);
    let mut buf = vec![0u8; 65536];
    loop {
        let n = unsafe { libc::recv(fd, buf.as_mut_ptr() as *mut _, buf.len(), 0) };
        if n <= 0 {
            continue;
        }
        let n = n as usize;
        d.rx.fetch_add(1, Relaxed);
        let p = *d.p.lock().unwrap();
        if p.down {
            d.drop_down.fetch_add(1, Relaxed);
            continue;
        }
        if p.loss_ppm > 0 && (rng.next() % 1_000_000) < p.loss_ppm as u64 {
            d.drop_loss.fetch_add(1, Relaxed);
            continue;
        }
        let now = Instant::now();
        let jit = if p.jitter_us > 0 {
            (rng.next() % (2 * p.jitter_us + 1)) as i64 - p.jitter_us as i64
        } else {
            0
        };
        let mut g = d.q.lock().unwrap();
        // rate limit: serialisation on a virtual wire
        let mut depart = now;
        if p.rate_kbit > 0 {
            let start = g.2.max(now);
            if start.duration_since(now) > Duration::from_micros(p.limit_us) {
                d.drop_queue.fetch_add(1, Relaxed);
                continue;
            }
            let ser = Duration::from_nanos((n as u64 + 24) * 8 * 1_000_000 / p.rate_kbit);
            g.2 = start + ser;
            depart = start + ser;
        }
        let base = (p.delay_us as i64 + jit).max(0) as u64;
        let rel = (depart + Duration::from_micros(base)).max(g.1);
        g.1 = rel;
        g.0.push_back((rel, buf[..n].to_vec()));
        drop(g);
        d.cv.notify_one();
    }
}

fn writer(fd: i32, d: Arc<Dir>) {
    loop {
        let mut g = d.q.lock().unwrap();
        while g.0.is_empty() {
            g = d.cv.wait(g).unwrap();
        }
        let (t, _) = g.0.front().unwrap();
        let now = Instant::now();
        if *t > now {
            let w = *t - now;
            drop(g);
            std::thread::sleep(w);
            continue;
        }
        let (_, pkt) = g.0.pop_front().unwrap();
        drop(g);
        unsafe { libc::send(fd, pkt.as_ptr() as *const _, pkt.len(), 0) };
        d.tx.fetch_add(1, Relaxed);
    }
}

fn new_dir() -> Arc<Dir> {
    let now = Instant::now();
    Arc::new(Dir {
        p: Mutex::new(Params::default()),
        q: Mutex::new((VecDeque::new(), now, now)),
        cv: Condvar::new(),
        rx: AtomicU64::new(0),
        tx: AtomicU64::new(0),
        drop_loss: AtomicU64::new(0),
        drop_down: AtomicU64::new(0),
        drop_queue: AtomicU64::new(0),
    })
}

fn show(name: &str, d: &Dir) -> String {
    let p = d.p.lock().unwrap();
    format!(
        "{name}: delay={}ms jitter={}ms loss={}% rate={}kbit limit={}ms {} | rx={} tx={} drop_loss={} drop_down={} drop_queue={}\n",
        p.delay_us as f64 / 1000.0, p.jitter_us as f64 / 1000.0, p.loss_ppm as f64 / 10000.0,
        p.rate_kbit, p.limit_us / 1000, if p.down { "DOWN" } else { "up" },
        d.rx.load(Relaxed), d.tx.load(Relaxed), d.drop_loss.load(Relaxed),
        d.drop_down.load(Relaxed), d.drop_queue.load(Relaxed)
    )
}

fn apply(cmd: &str, ab: &Dir, ba: &Dir) -> String {
    let mut dirs: Vec<&Dir> = vec![ab, ba];
    let mut out = String::new();
    for tok in cmd.split_whitespace() {
        let (k, v) = tok.split_once('=').unwrap_or((tok, ""));
        let f: f64 = v.parse().unwrap_or(0.0);
        match k {
            "dir" => {
                dirs = match v {
                    "ab" => vec![ab],
                    "ba" => vec![ba],
                    _ => vec![ab, ba],
                }
            }
            "show" => {
                out += &show("ab", ab);
                out += &show("ba", ba);
            }
            _ => {
                for d in &dirs {
                    let mut p = d.p.lock().unwrap();
                    match k {
                        "delay" => p.delay_us = (f * 1000.0) as u64,
                        "jitter" => p.jitter_us = (f * 1000.0) as u64,
                        "loss" => p.loss_ppm = (f * 10000.0) as u32,
                        "rate" => p.rate_kbit = f as u64,
                        "limit" => p.limit_us = (f * 1000.0) as u64,
                        "down" => p.down = true,
                        "up" => p.down = false,
                        "reset" => *p = Params::default(),
                        _ => out += &format!("unknown {k}\n"),
                    }
                }
            }
        }
    }
    if out.is_empty() {
        out = "ok\n".into();
    }
    out
}

fn main() {
    let a: Vec<String> = std::env::args().collect();
    match a.get(1).map(|s| s.as_str()) {
        Some("bridge") if a.len() == 5 => {
            let (fa, fb) = (packet_socket(&a[2]), packet_socket(&a[3]));
            let (ab, ba) = (new_dir(), new_dir());
            let seed = Instant::now().elapsed().as_nanos() as u64 ^ std::process::id() as u64 ^ 0x9E3779B97F4A7C15;
            for (rfd, wfd, d, s) in [(fa, fb, ab.clone(), seed), (fb, fa, ba.clone(), seed.rotate_left(17))] {
                let d2 = d.clone();
                std::thread::spawn(move || reader(rfd, d, s));
                std::thread::spawn(move || writer(wfd, d2));
            }
            let _ = std::fs::remove_file(&a[4]);
            let ctl = UnixDatagram::bind(&a[4]).expect("bind control socket");
            let stop = AtomicBool::new(false);
            let mut buf = [0u8; 4096];
            while !stop.load(Relaxed) {
                if let Ok((n, from)) = ctl.recv_from(&mut buf) {
                    let r = apply(&String::from_utf8_lossy(&buf[..n]), &ab, &ba);
                    if let Some(p) = from.as_pathname() {
                        let _ = ctl.send_to(r.as_bytes(), p);
                    }
                }
            }
        }
        Some("ctl") if a.len() >= 4 => {
            let me = format!("/tmp/netemu-ctl-{}.sock", std::process::id());
            let _ = std::fs::remove_file(&me);
            let s = UnixDatagram::bind(&me).unwrap();
            s.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
            s.send_to(a[3..].join(" ").as_bytes(), &a[2]).expect("send to emulator");
            let mut buf = [0u8; 4096];
            let r = s.recv(&mut buf);
            let _ = std::fs::remove_file(&me);
            match r {
                Ok(n) => print!("{}", String::from_utf8_lossy(&buf[..n])),
                Err(e) => {
                    eprintln!("no reply: {e}");
                    std::process::exit(1)
                }
            }
        }
        _ => {
            eprintln!("usage: netemu bridge <ifA> <ifB> <ctl.sock> | netemu ctl <ctl.sock> <args...>");
            std::process::exit(2)
        }
    }
}
