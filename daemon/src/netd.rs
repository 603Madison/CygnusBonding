//! cygnus-netd: the router's small privileged network helper.
//!
//! * WAN health: pings each WAN's monitor targets through that WAN
//!   (ICMP datagram socket + SO_BINDTODEVICE) once per second. A WAN is
//!   unhealthy after 3 s without any reply, healthy again after 2
//!   consecutive answered rounds.
//! * Fallback load balancing: keeps nftables `@lb_slots` weighted over
//!   healthy WANs (used only for traffic that isn't tunneled, or whose
//!   tunnel is down: see router.rs for the rule layout).
//! * Router-local default route: table 99 points at the first healthy WAN.
//! * Tunnel transitions: watches each tunnel's tun carrier (driven by
//!   cygnusd). On DOWN it deletes the conntrack entries of that tunnel's
//!   networks, so in-flight flows are re-evaluated (NAT out a WAN) instead
//!   of leaking out un-NATed. On UP it deletes the UDP/ICMP flows that were
//!   pinned to a WAN during the outage, so calls move back into the tunnel;
//!   TCP flows stay on their WAN until they end (moving them would reset
//!   them anyway).
//! * Alerts (email via /usr/lib/cygnus/alert) for WANs or tunnels down for
//!   more than 30 s, and their recovery.
//!
//! Runs as root uid with only CAP_NET_ADMIN/CAP_NET_RAW (systemd unit).

use crate::router::{NetdConfig, lb_slots};
use anyhow::{Context, Result};
use std::collections::HashMap;
use std::net::{SocketAddrV4, UdpSocket};
use std::os::fd::FromRawFd;
use std::process::Command;
use std::time::{Duration, Instant};

const ALERT_AFTER: Duration = Duration::from_secs(30);

fn log(msg: std::fmt::Arguments) {
    eprintln!("[netd] {msg}");
}

fn icmp_socket(iface: &str) -> Result<UdpSocket> {
    let fd = unsafe {
        libc::socket(
            libc::AF_INET,
            libc::SOCK_DGRAM | libc::SOCK_CLOEXEC | libc::SOCK_NONBLOCK,
            libc::IPPROTO_ICMP,
        )
    };
    if fd < 0 {
        return Err(std::io::Error::last_os_error())
            .context("ICMP socket (check net.ipv4.ping_group_range)");
    }
    // ICMP datagram sockets share UdpSocket's send_to/recv API
    let s = unsafe { UdpSocket::from_raw_fd(fd) };
    let r = unsafe {
        libc::setsockopt(
            fd,
            libc::SOL_SOCKET,
            libc::SO_BINDTODEVICE,
            iface.as_ptr() as *const libc::c_void,
            iface.len() as u32,
        )
    };
    if r < 0 {
        return Err(std::io::Error::last_os_error()).with_context(|| format!("bind {iface}"));
    }
    Ok(s)
}

struct WanState {
    sock: Option<UdpSocket>,
    healthy: bool,
    last_reply: Option<Instant>,
    good_rounds: u32,
    answered_this_round: bool,
    seq: u16,
    sent: HashMap<u16, Instant>,
    rtt_ms: Option<f64>,
    changed_at: Instant,
    alerted_down: bool,
}

fn run_cmd(cmd: &str, args: &[&str], stdin: Option<&str>) -> bool {
    use std::io::Write;
    let mut c = Command::new(cmd);
    c.args(args)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    if stdin.is_some() {
        c.stdin(std::process::Stdio::piped());
    }
    match c.spawn() {
        Ok(mut ch) => {
            if let (Some(s), Some(mut i)) = (stdin, ch.stdin.take()) {
                let _ = i.write_all(s.as_bytes());
            }
            ch.wait().map(|s| s.success()).unwrap_or(false)
        }
        Err(_) => false,
    }
}

fn alert(msg: &str) {
    log(format_args!("ALERT {msg}"));
    let _ = Command::new("/usr/lib/cygnus/alert").arg(msg).status();
}

fn apply_slots(slots: &[u32]) -> bool {
    let el: Vec<String> = slots
        .iter()
        .enumerate()
        .map(|(k, m)| format!("{k} : {m:#x}"))
        .collect();
    let script = format!(
        "flush map inet cygnus lb_slots\nadd element inet cygnus lb_slots {{ {} }}\n",
        el.join(", ")
    );
    run_cmd("nft", &["-f", "-"], Some(&script))
}

/// Default route of WAN table `t` as (gateway, dev), via `ip -j`.
fn table_default(t: usize) -> Option<(Option<String>, String)> {
    let o = Command::new("ip")
        .args([
            "-j",
            "-4",
            "route",
            "show",
            "table",
            &t.to_string(),
            "default",
        ])
        .output()
        .ok()?;
    let v: serde_json::Value = serde_json::from_slice(&o.stdout).ok()?;
    let r = v.as_array()?.first()?;
    Some((
        r["gateway"].as_str().map(String::from),
        r["dev"].as_str()?.to_string(),
    ))
}

/// Tunnel usable as seen by *routing*. Uses operstate, not carrier: the
/// carrier bit flips immediately, but the kernel marks routes "linkdown" (and
/// updates operstate) only when linkwatch processes the event, up to ~1 s
/// later. Flushing conntrack before routing has switched would just recreate
/// the same un-NATed entries.
/// Queried over netlink (`ip -j link`), not sysfs: sysfs shows the network
/// namespace it was mounted in, which inside containers isn't ours.
fn carrier(iface: &str) -> bool {
    crate::router::link_info(iface)
        .map(|l| matches!(l["operstate"].as_str(), Some("UP") | Some("UNKNOWN")))
        .unwrap_or(false)
}

pub fn run(cfg_path: &str) -> Result<()> {
    let cfg: NetdConfig = serde_json::from_str(&std::fs::read_to_string(cfg_path)?)?;
    log(format_args!(
        "starting: {} WAN(s), {} tunnel(s)",
        cfg.wans.len(),
        cfg.tunnels.len()
    ));
    let now = Instant::now();
    let mut wans: Vec<WanState> = cfg
        .wans
        .iter()
        .map(|_| WanState {
            sock: None,
            healthy: true, // optimistic at start; corrected within 3 s
            last_reply: Some(now),
            good_rounds: 0,
            answered_this_round: false,
            seq: 0,
            sent: HashMap::new(),
            rtt_ms: None,
            changed_at: now,
            alerted_down: false,
        })
        .collect();
    let mut tun_up: Vec<Option<bool>> = vec![None; cfg.tunnels.len()];
    let mut tun_changed: Vec<Instant> = vec![now; cfg.tunnels.len()];
    let mut tun_alerted: Vec<bool> = vec![false; cfg.tunnels.len()];
    let mut last_slots: Vec<u32> = Vec::new();
    let mut last_local: Option<(Option<String>, String)> = None;
    let mut next_round = Instant::now();
    let mut tick: u32 = 0;
    let mut buf = [0u8; 1500];
    loop {
        let now = Instant::now();
        // ---- receive echo replies
        for w in wans.iter_mut() {
            if let Some(s) = &w.sock {
                while let Ok(n) = s.recv(&mut buf) {
                    if n >= 8 && buf[0] == 0 {
                        let seq = u16::from_be_bytes([buf[6], buf[7]]);
                        if let Some(t) = w.sent.remove(&seq) {
                            w.last_reply = Some(now);
                            w.answered_this_round = true;
                            w.rtt_ms = Some(now.duration_since(t).as_secs_f64() * 1000.0);
                        }
                    }
                }
            }
        }
        // ---- once per second: probe round + decisions
        if now >= next_round {
            next_round = now + Duration::from_secs(1);
            let mut changed = false;
            for (k, w) in wans.iter_mut().enumerate() {
                let c = &cfg.wans[k];
                if w.answered_this_round {
                    w.good_rounds += 1;
                } else {
                    w.good_rounds = 0;
                }
                w.answered_this_round = false;
                let silent = w
                    .last_reply
                    .is_none_or(|t| now.duration_since(t) > Duration::from_secs(3));
                let new = if w.healthy {
                    !silent
                } else {
                    w.good_rounds >= 2
                };
                if new != w.healthy {
                    w.healthy = new;
                    w.changed_at = now;
                    changed = true;
                    log(format_args!(
                        "WAN {} -> {}",
                        c.name,
                        if new { "healthy" } else { "DOWN" }
                    ));
                    if new && w.alerted_down {
                        alert(&format!("WAN {} recovered", c.name));
                        w.alerted_down = false;
                    }
                }
                if !w.healthy && !w.alerted_down && now.duration_since(w.changed_at) >= ALERT_AFTER
                {
                    alert(&format!(
                        "WAN {} ({}) has been down for 30 s",
                        c.name, c.interface
                    ));
                    w.alerted_down = true;
                }
                if w.sock.is_none() {
                    w.sock = icmp_socket(&c.interface)
                        .map_err(|e| log(format_args!("WAN {}: {e:#}", c.name)))
                        .ok();
                }
                if let Some(s) = &w.sock {
                    w.sent
                        .retain(|_, t| now.duration_since(*t) < Duration::from_secs(5));
                    for tgt in &c.targets {
                        w.seq = w.seq.wrapping_add(1);
                        let mut p = [0u8; 16];
                        p[0] = 8; // echo request; kernel fills id + checksum
                        p[6..8].copy_from_slice(&w.seq.to_be_bytes());
                        if s.send_to(&p, SocketAddrV4::new(*tgt, 0)).is_ok() {
                            w.sent.insert(w.seq, now);
                        }
                    }
                }
            }
            // load-balancing slots
            let wl: Vec<(usize, u32, bool)> = cfg
                .wans
                .iter()
                .map(|w| (w.index, w.down_kbps, w.standby))
                .collect();
            let h: Vec<bool> = wans.iter().map(|w| w.healthy).collect();
            let slots = lb_slots(&wl, &h);
            if slots != last_slots || changed {
                if apply_slots(&slots) {
                    last_slots = slots;
                } else {
                    log(format_args!("failed to update nft lb_slots"));
                }
            }
            // router-local default route (table 99): first healthy WAN with a route
            let pick = cfg
                .wans
                .iter()
                .zip(&wans)
                .filter(|(c, s)| s.healthy && !c.standby)
                .chain(
                    cfg.wans
                        .iter()
                        .zip(&wans)
                        .filter(|(c, s)| s.healthy && c.standby),
                )
                .chain(cfg.wans.iter().zip(&wans))
                .find_map(|(c, _)| table_default(100 + c.index));
            if pick != last_local {
                if let Some((gw, dev)) = &pick {
                    let mut a = vec!["route", "replace", "default"];
                    if let Some(g) = gw {
                        a.extend(["via", g.as_str()]);
                    }
                    a.extend(["dev", dev.as_str(), "table", "99"]);
                    if run_cmd("ip", &a, None) {
                        log(format_args!("router-local default via {dev}"));
                    }
                }
                last_local = pick;
            }
            write_status(&cfg, &wans, &tun_up, &last_slots);
        }
        // ---- tunnel carriers (every 200 ms)
        tick = tick.wrapping_add(1);
        for (i, t) in cfg.tunnels.iter().enumerate() {
            if !tick.is_multiple_of(10) {
                break;
            }
            let up = carrier(&t.interface);
            if tun_up[i] != Some(up) {
                let first = tun_up[i].is_none();
                tun_up[i] = Some(up);
                tun_changed[i] = now;
                log(format_args!(
                    "tunnel {} carrier {}",
                    t.name,
                    if up { "up" } else { "down" }
                ));
                if !first {
                    flush_conntrack(&t.subnets, up);
                }
                if up && tun_alerted[i] {
                    alert(&format!("tunnel {} recovered", t.name));
                    tun_alerted[i] = false;
                }
            }
            if tun_up[i] == Some(false)
                && !tun_alerted[i]
                && now.duration_since(tun_changed[i]) >= ALERT_AFTER
            {
                alert(&format!(
                    "tunnel {} has been down for 30 s; its networks use plain WAN load balancing",
                    t.name
                ));
                tun_alerted[i] = true;
            }
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn flush_conntrack(subnets: &[String], up: bool) {
    for s in subnets {
        if up {
            // calls/ICMP pinned to a WAN during the outage move back
            for p in ["udp", "icmp"] {
                run_cmd(
                    "conntrack",
                    &["-D", "-s", s, "-p", p, "--mark", "0x100/0xf00"],
                    None,
                );
            }
        } else {
            run_cmd("conntrack", &["-D", "-s", s], None);
        }
        log(format_args!(
            "conntrack flushed for {s} ({})",
            if up {
                "tunnel up: udp/icmp"
            } else {
                "tunnel down: all"
            }
        ));
    }
}

fn write_status(cfg: &NetdConfig, wans: &[WanState], tun_up: &[Option<bool>], slots: &[u32]) {
    let w: Vec<serde_json::Value> = cfg
        .wans
        .iter()
        .zip(wans)
        .map(|(c, s)| {
            let share = slots
                .iter()
                .filter(|&&m| m == 0x10 + c.index as u32)
                .count()
                * 5;
            serde_json::json!({"name": c.name, "interface": c.interface, "healthy": s.healthy,
                "rtt_ms": s.rtt_ms, "lb_share_pct": share, "standby": c.standby,
                "has_route": table_default(100 + c.index).is_some()})
        })
        .collect();
    let t: Vec<serde_json::Value> = cfg
        .tunnels
        .iter()
        .zip(tun_up)
        .map(|(c, u)| serde_json::json!({"name": c.name, "carrier": u, "subnets": c.subnets}))
        .collect();
    let j = serde_json::json!({"wans": w, "tunnels": t});
    let _ = std::fs::create_dir_all("/run/cygnus");
    let _ = std::fs::write("/run/cygnus/netd.json.tmp", j.to_string());
    let _ = std::fs::rename("/run/cygnus/netd.json.tmp", "/run/cygnus/netd.json");
}
