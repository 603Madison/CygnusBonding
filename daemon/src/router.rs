//! Router integration: the single config store (`/etc/cygnus/router.json`)
//! and the renderer that turns it into systemd-networkd, nftables, cygnusd
//! instance, netd, msmtp and apt configuration.
//!
//! The Cockpit page edits router.json (through `cygnusd router apply`, run
//! as root via Cockpit's superuser channel). Everything else on the router
//! is generated from it, so a config backup is router.json plus the keys.
//!
//! Numbering (all derived from list positions, so the config stays simple):
//!   WAN i      routing table 100+i, LB mark 0x10+i, sticky mark 0x100+i
//!   tunnel t   routing table 200+t, metrics 127.0.0.1:9610+t
//!   table 99   router-local default route (maintained by netd)
//!
//! Policy rules, in priority order:
//!    90  lookup main, suppress_prefixlength 0  (connected/LAN routes win)
//!   100  oif <wan i> -> table 100+i           (cygnusd's per-WAN sockets)
//!   150  fwmark 0x100+i -> 100+i              (flows that started on WAN i stay there)
//!   200  from <vlan subnet> -> 200+t          (tunnel; skipped while its carrier is off)
//!   300  fwmark 0x10+i -> 100+i               (load-balanced choice for new flows)
//!   310+ fwmark 0x10+i -> other WAN tables     (spill-over if WAN i has no route)
//!   320  iif lo -> 99, then 330+ iif lo -> 100+i  (router's own traffic)

use anyhow::{Context, Result, anyhow, bail};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::fmt::Write as _;
use std::net::Ipv4Addr;
use std::path::{Path, PathBuf};

pub const CONFIG: &str = "/etc/cygnus/router.json";
pub const STATE_DIR: &str = "/var/lib/cygnus";
pub const KEY_DIR: &str = "/etc/cygnus/keys";
pub const MAX_WANS: usize = 8;

// ------------------------------------------------------------------ model

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct RouterConfig {
    #[serde(default = "d_version")]
    pub version: u32,
    #[serde(default = "d_hostname")]
    pub hostname: String,
    pub wans: Vec<Wan>,
    pub lan: Lan,
    #[serde(default)]
    pub vlans: Vec<Vlan>,
    #[serde(default)]
    pub tunnels: Vec<Tunnel>,
    #[serde(default)]
    pub alerts: Alerts,
    #[serde(default)]
    pub updates: Updates,
    /// upstream DNS handed to clients and used by the router itself
    #[serde(default = "d_dns")]
    pub dns: Vec<Ipv4Addr>,
}
fn d_version() -> u32 {
    1
}
fn d_hostname() -> String {
    "cygnus".into()
}
fn d_dns() -> Vec<Ipv4Addr> {
    vec![Ipv4Addr::new(1, 1, 1, 1), Ipv4Addr::new(9, 9, 9, 9)]
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Wan {
    pub name: String,
    pub interface: String,
    /// "dhcp" or "static"
    #[serde(default = "d_dhcp")]
    pub addressing: String,
    pub address: Option<String>, // static: "a.b.c.d/len"
    pub gateway: Option<Ipv4Addr>,
    #[serde(default)]
    pub down_kbps: u32,
    #[serde(default)]
    pub up_kbps: u32,
    /// "active" or "standby" (standby only used when no active WAN works)
    #[serde(default = "d_active")]
    pub role: String,
    /// probe interval for tunnel links on this WAN
    pub probe_interval_ms: Option<u16>,
    /// hosts pinged by netd to decide whether this WAN works (fallback LB)
    #[serde(default = "d_targets")]
    pub monitor_targets: Vec<Ipv4Addr>,
    #[serde(default = "d_true")]
    pub enabled: bool,
}
fn d_dhcp() -> String {
    "dhcp".into()
}
fn d_active() -> String {
    "active".into()
}
fn d_targets() -> Vec<Ipv4Addr> {
    vec![Ipv4Addr::new(1, 1, 1, 1), Ipv4Addr::new(9, 9, 9, 9)]
}
fn d_true() -> bool {
    true
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Dhcp {
    #[serde(default = "d_true")]
    pub enabled: bool,
    #[serde(default = "d_pool_off")]
    pub pool_offset: u32,
    #[serde(default = "d_pool_size")]
    pub pool_size: u32,
}
fn d_pool_off() -> u32 {
    100
}
fn d_pool_size() -> u32 {
    100
}
impl Default for Dhcp {
    fn default() -> Self {
        Dhcp {
            enabled: true,
            pool_offset: 100,
            pool_size: 100,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Lan {
    pub interface: String,
    /// router address and prefix, e.g. "192.168.1.1/24"
    pub address: String,
    #[serde(default)]
    pub dhcp: Dhcp,
    /// tunnel carrying this (untagged) LAN's internet traffic; null = WANs
    pub tunnel: Option<String>,
    /// allow the web UI and SSH from this network
    #[serde(default = "d_true")]
    pub management: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Vlan {
    pub name: String,
    pub id: u16,
    pub address: String,
    #[serde(default)]
    pub dhcp: Dhcp,
    pub tunnel: Option<String>,
    #[serde(default)]
    pub management: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Tunnel {
    pub name: String,
    /// "duplicate" | "bond_failover" | "bond_fec"
    pub mode: String,
    /// aggregator "host:port"
    pub aggregator: String,
    pub server_public_key: String,
    /// tunnel transfer address on the router side, e.g. "10.99.0.2/30"
    pub address: String,
    #[serde(default = "d_mtu")]
    pub mtu: u16,
    /// WAN names used by this tunnel (default: all enabled WANs)
    #[serde(default)]
    pub wans: Vec<String>,
    #[serde(default = "d_fec_k")]
    pub fec_k: u8,
    #[serde(default = "d_fec_m")]
    pub fec_m: u8,
    #[serde(default = "d_true")]
    pub enabled: bool,
}
fn d_mtu() -> u16 {
    1380
}
fn d_fec_k() -> u8 {
    2
}
fn d_fec_m() -> u8 {
    1
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(deny_unknown_fields)]
pub struct Alerts {
    #[serde(default)]
    pub email: Option<Email>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Email {
    #[serde(default = "d_true")]
    pub enabled: bool,
    pub to: String,
    pub from: String,
    pub smtp_host: String,
    #[serde(default = "d_smtp_port")]
    pub smtp_port: u16,
    /// "starttls" | "tls" | "none"
    #[serde(default = "d_starttls")]
    pub tls: String,
    pub username: Option<String>,
    // the password lives in /etc/cygnus/keys/smtp-password (never in JSON)
}
fn d_smtp_port() -> u16 {
    587
}
fn d_starttls() -> String {
    "starttls".into()
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Updates {
    #[serde(default = "d_true")]
    pub auto_reboot: bool,
    #[serde(default = "d_reboot")]
    pub reboot_time: String,
}
fn d_reboot() -> String {
    "04:30".into()
}
impl Default for Updates {
    fn default() -> Self {
        Updates {
            auto_reboot: true,
            reboot_time: d_reboot(),
        }
    }
}

// ------------------------------------------------------------- validation

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Cidr {
    pub addr: Ipv4Addr,
    pub len: u8,
}
impl Cidr {
    pub fn parse(s: &str) -> Result<Cidr> {
        let (a, l) = s
            .split_once('/')
            .ok_or_else(|| anyhow!("{s:?}: expected address/prefix"))?;
        let addr: Ipv4Addr = a.parse().map_err(|_| anyhow!("{s:?}: bad IPv4 address"))?;
        let len: u8 = l.parse().map_err(|_| anyhow!("{s:?}: bad prefix length"))?;
        if len > 32 {
            bail!("{s:?}: prefix length > 32");
        }
        Ok(Cidr { addr, len })
    }
    fn mask(&self) -> u32 {
        if self.len == 0 {
            0
        } else {
            u32::MAX << (32 - self.len)
        }
    }
    pub fn network(&self) -> Cidr {
        Cidr {
            addr: Ipv4Addr::from(u32::from(self.addr) & self.mask()),
            len: self.len,
        }
    }
    pub fn overlaps(&self, o: &Cidr) -> bool {
        let m = self.mask() & o.mask();
        (u32::from(self.addr) & m) == (u32::from(o.addr) & m)
    }
    pub fn hosts(&self) -> u32 {
        if self.len >= 31 {
            0
        } else {
            (1u32 << (32 - self.len)) - 2
        }
    }
}
impl std::fmt::Display for Cidr {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}/{}", self.addr, self.len)
    }
}

fn valid_name(s: &str, max: usize) -> bool {
    !s.is_empty()
        && s.len() <= max
        && s.chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
        && !s.starts_with('-')
}
fn valid_ifname(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 15
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.')
}
/// Names that end up in generated files: no whitespace/quotes/newlines.
fn safe_text(s: &str) -> bool {
    !s.chars()
        .any(|c| c.is_control() || c == '"' || c == '\\' || c == '\'')
}

impl RouterConfig {
    pub fn load(path: &Path) -> Result<RouterConfig> {
        let s = std::fs::read_to_string(path).with_context(|| format!("read {path:?}"))?;
        let c: RouterConfig =
            serde_json::from_str(&s).with_context(|| format!("parse {path:?}"))?;
        c.validate()?;
        Ok(c)
    }

    pub fn tunnel_index(&self, name: &str) -> Option<usize> {
        self.tunnels.iter().position(|t| t.name == name)
    }

    pub fn enabled_wans(&self) -> impl Iterator<Item = (usize, &Wan)> {
        self.wans.iter().enumerate().filter(|(_, w)| w.enabled)
    }

    /// All validation lives here; the UI shows these messages verbatim.
    pub fn validate(&self) -> Result<()> {
        if self.version != 1 {
            bail!("unsupported config version {}", self.version);
        }
        if !valid_name(&self.hostname, 63) {
            bail!("hostname: lowercase letters, digits, '-'");
        }
        if self.wans.is_empty() || self.wans.len() > MAX_WANS {
            bail!("need 1..={MAX_WANS} WANs");
        }
        let mut ifaces = BTreeSet::new();
        let mut names = BTreeSet::new();
        for w in &self.wans {
            if !valid_name(&w.name, 15) {
                bail!("WAN name {:?}: 1-15 of [a-z0-9-]", w.name);
            }
            if !names.insert(w.name.clone()) {
                bail!("duplicate WAN name {:?}", w.name);
            }
            if !valid_ifname(&w.interface) || !ifaces.insert(w.interface.clone()) {
                bail!(
                    "WAN {}: bad or duplicate interface {:?}",
                    w.name,
                    w.interface
                );
            }
            match w.addressing.as_str() {
                "dhcp" => {}
                "static" => {
                    let a = w
                        .address
                        .as_deref()
                        .ok_or_else(|| anyhow!("WAN {}: static needs address", w.name))?;
                    let c = Cidr::parse(a).with_context(|| format!("WAN {}", w.name))?;
                    let g = w
                        .gateway
                        .ok_or_else(|| anyhow!("WAN {}: static needs gateway", w.name))?;
                    if !c.overlaps(&Cidr { addr: g, len: 32 }) {
                        bail!("WAN {}: gateway {g} not in {c}", w.name);
                    }
                }
                o => bail!("WAN {}: addressing {o:?} (dhcp|static)", w.name),
            }
            if w.role != "active" && w.role != "standby" {
                bail!("WAN {}: role must be active or standby", w.name);
            }
            if w.monitor_targets.is_empty() {
                bail!("WAN {}: at least one monitor target", w.name);
            }
            if let Some(p) = w.probe_interval_ms
                && !(5..=5000).contains(&p)
            {
                bail!("WAN {}: probe interval 5..5000 ms", w.name);
            }
        }
        if self.wans.iter().all(|w| !w.enabled) {
            bail!("at least one WAN must be enabled");
        }
        if !valid_ifname(&self.lan.interface) || ifaces.contains(&self.lan.interface) {
            bail!(
                "LAN interface {:?} invalid or also a WAN",
                self.lan.interface
            );
        }
        let mut nets: Vec<(String, Cidr)> = Vec::new();
        let lan = Cidr::parse(&self.lan.address).context("LAN address")?;
        check_dhcp("LAN", &lan, &self.lan.dhcp)?;
        nets.push(("LAN".into(), lan));
        let mut vids = BTreeSet::new();
        for v in &self.vlans {
            if !valid_name(&v.name, 10) {
                bail!("VLAN name {:?}: 1-10 of [a-z0-9-]", v.name);
            }
            if !(1..=4094).contains(&v.id) || !vids.insert(v.id) {
                bail!("VLAN {}: id {} invalid or duplicate", v.name, v.id);
            }
            if !names.insert(format!("vlan:{}", v.name)) {
                bail!("duplicate VLAN name {:?}", v.name);
            }
            let c = Cidr::parse(&v.address).with_context(|| format!("VLAN {}", v.name))?;
            check_dhcp(&v.name, &c, &v.dhcp)?;
            nets.push((v.name.clone(), c));
        }
        let mut tnames = BTreeSet::new();
        for t in &self.tunnels {
            if !valid_name(&t.name, 11) {
                bail!("tunnel name {:?}: 1-11 of [a-z0-9-]", t.name);
            }
            if !tnames.insert(t.name.clone()) {
                bail!("duplicate tunnel {:?}", t.name);
            }
            if !matches!(t.mode.as_str(), "duplicate" | "bond_failover" | "bond_fec") {
                bail!("tunnel {}: mode {:?}", t.name, t.mode);
            }
            if t.aggregator.is_empty() || !safe_text(&t.aggregator) || !t.aggregator.contains(':') {
                bail!("tunnel {}: aggregator must be host:port", t.name);
            }
            crate::crypto::b64d(&t.server_public_key)
                .with_context(|| format!("tunnel {}: server public key", t.name))?;
            let c =
                Cidr::parse(&t.address).with_context(|| format!("tunnel {} address", t.name))?;
            nets.push((format!("tunnel {}", t.name), c));
            if !(576..=9000).contains(&t.mtu) {
                bail!("tunnel {}: mtu 576..9000", t.name);
            }
            if t.fec_k == 0 || t.fec_k as usize + t.fec_m as usize > 16 {
                bail!("tunnel {}: FEC 1<=k, k+m<=16", t.name);
            }
            for w in &t.wans {
                if !self.wans.iter().any(|x| &x.name == w) {
                    bail!("tunnel {}: unknown WAN {w:?}", t.name);
                }
            }
        }
        for (i, (an, a)) in nets.iter().enumerate() {
            for (bn, b) in &nets[i + 1..] {
                if a.overlaps(b) {
                    bail!("{an} ({a}) overlaps {bn} ({b})");
                }
            }
        }
        for (what, tun) in std::iter::once(("LAN", &self.lan.tunnel))
            .chain(self.vlans.iter().map(|v| (v.name.as_str(), &v.tunnel)))
        {
            if let Some(t) = tun
                && !tnames.contains(t)
            {
                bail!("{what}: unknown tunnel {t:?}");
            }
        }
        if let Some(e) = &self.alerts.email {
            for (k, v) in [
                ("to", &e.to),
                ("from", &e.from),
                ("smtp_host", &e.smtp_host),
            ] {
                if v.is_empty() || !safe_text(v) || v.contains(char::is_whitespace) {
                    bail!("email {k}: invalid");
                }
            }
            if !matches!(e.tls.as_str(), "starttls" | "tls" | "none") {
                bail!("email tls: starttls|tls|none");
            }
            if let Some(u) = &e.username
                && (!safe_text(u) || u.contains(char::is_whitespace))
            {
                bail!("email username invalid");
            }
        }
        let rt = &self.updates.reboot_time;
        let ok = rt.len() == 5
            && rt.as_bytes()[2] == b':'
            && rt[..2].parse::<u8>().is_ok_and(|h| h < 24)
            && rt[3..].parse::<u8>().is_ok_and(|m| m < 60);
        if !ok {
            bail!("reboot time must be HH:MM");
        }
        Ok(())
    }

    /// Subnets whose internet traffic goes through tunnel `t`.
    pub fn tunnel_subnets(&self, t: &str) -> Vec<Cidr> {
        let mut v = Vec::new();
        if self.lan.tunnel.as_deref() == Some(t) {
            v.push(Cidr::parse(&self.lan.address).unwrap().network());
        }
        for vl in &self.vlans {
            if vl.tunnel.as_deref() == Some(t) {
                v.push(Cidr::parse(&vl.address).unwrap().network());
            }
        }
        v
    }

    pub fn lan_ifaces(&self) -> Vec<String> {
        std::iter::once(self.lan.interface.clone())
            .chain(self.vlans.iter().map(vlan_ifname))
            .collect()
    }
}

fn check_dhcp(what: &str, c: &Cidr, d: &Dhcp) -> Result<()> {
    if d.enabled && (d.pool_size == 0 || d.pool_offset + d.pool_size > c.hosts()) {
        bail!(
            "{what}: DHCP pool {}+{} does not fit {}",
            d.pool_offset,
            d.pool_size,
            c
        );
    }
    Ok(())
}

pub fn vlan_ifname(v: &Vlan) -> String {
    format!("vlan{}", v.id)
}
pub fn tun_ifname(t: &Tunnel) -> String {
    format!("cyg-{}", t.name)
}

// --------------------------------------------------------------- render

#[derive(Debug, Clone, PartialEq)]
pub struct RFile {
    pub path: PathBuf,
    pub content: String,
    pub mode: u32,
    /// group-readable by the daemon user
    pub group_cygnus: bool,
}
fn rf(path: &str, content: String) -> RFile {
    RFile {
        path: PathBuf::from(path),
        content,
        mode: 0o644,
        group_cygnus: false,
    }
}

const HDR: &str = "# Generated by cygnusd router from /etc/cygnus/router.json. Do not edit:\n# changes are overwritten on the next apply. Use the Cygnus page in Cockpit.\n";

pub fn render(c: &RouterConfig) -> Result<Vec<RFile>> {
    c.validate()?;
    let mut out = Vec::new();
    let wans: Vec<(usize, &Wan)> = c.enabled_wans().collect();

    // ---- WANs
    for &(i, w) in &wans {
        let mut s = String::from(HDR);
        let t = 100 + i;
        let _ = writeln!(s, "[Match]\nName={}\n", w.interface);
        let _ = writeln!(s, "[Link]\nRequiredForOnline=no\n");
        let _ = writeln!(s, "[Network]\nIPv6AcceptRA=no\nLinkLocalAddressing=no");
        if w.addressing == "dhcp" {
            let _ = writeln!(
                s,
                "DHCP=ipv4\n\n[DHCPv4]\nRouteTable={t}\nUseDNS=no\nUseHostname=no\nUseDomains=no\n"
            );
        } else {
            let _ = writeln!(s, "Address={}\n", w.address.as_deref().unwrap());
            let _ = writeln!(s, "[Route]\nGateway={}\nTable={t}\n", w.gateway.unwrap());
        }
        let _ = writeln!(
            s,
            "[RoutingPolicyRule]\nOutgoingInterface={}\nTable={t}\nPriority=100\n",
            w.interface
        );
        let _ = writeln!(
            s,
            "[RoutingPolicyRule]\nFirewallMark={:#x}\nTable={t}\nPriority=150\n",
            0x100 + i
        );
        let _ = writeln!(
            s,
            "[RoutingPolicyRule]\nFirewallMark={:#x}\nTable={t}\nPriority=300\n",
            0x10 + i
        );
        // spill-over: if this WAN has no route, its LB share goes elsewhere
        for (k, &(j, _)) in wans.iter().enumerate() {
            if j != i {
                let _ = writeln!(
                    s,
                    "[RoutingPolicyRule]\nFirewallMark={:#x}\nTable={}\nPriority={}\n",
                    0x10 + i,
                    100 + j,
                    310 + k
                );
            }
        }
        // router-local traffic: fallback tables if netd isn't maintaining 99
        let _ = writeln!(
            s,
            "[RoutingPolicyRule]\nIncomingInterface=lo\nTable={t}\nPriority={}\n",
            330 + i
        );
        out.push(rf(
            &format!("/etc/systemd/network/50-cygnus-wan-{}.network", w.name),
            s,
        ));
    }

    // ---- LAN + VLANs
    let lan_net = |iface: &str, addr: &str, d: &Dhcp, extra: &str| -> String {
        let mut s = String::from(HDR);
        let _ = writeln!(s, "[Match]\nName={iface}\n\n[Link]\nRequiredForOnline=no\n");
        let _ = writeln!(
            s,
            "[Network]\nAddress={addr}\nConfigureWithoutCarrier=yes\nIPv6AcceptRA=no\nLinkLocalAddressing=no"
        );
        if d.enabled {
            let _ = writeln!(s, "DHCPServer=yes");
        }
        s.push_str(extra);
        s.push('\n');
        if d.enabled {
            let dns: Vec<String> = c.dns.iter().map(|d| d.to_string()).collect();
            let _ = writeln!(
                s,
                "[DHCPServer]\nPoolOffset={}\nPoolSize={}\nEmitDNS=yes\nDNS={}\nEmitRouter=yes\n",
                d.pool_offset,
                d.pool_size,
                dns.join(" ")
            );
        }
        s
    };
    let mut lan_extra = String::new();
    for v in &c.vlans {
        let _ = writeln!(lan_extra, "VLAN={}", vlan_ifname(v));
    }
    let mut lan_s = lan_net(&c.lan.interface, &c.lan.address, &c.lan.dhcp, &lan_extra);
    // main table first, but without its default route (there is none anyway)
    lan_s.push_str("[RoutingPolicyRule]\nTable=main\nSuppressPrefixLength=0\nPriority=90\n\n");
    lan_s.push_str("[RoutingPolicyRule]\nIncomingInterface=lo\nTable=99\nPriority=320\n");
    out.push(rf("/etc/systemd/network/50-cygnus-lan.network", lan_s));
    for v in &c.vlans {
        let ifn = vlan_ifname(v);
        out.push(rf(
            &format!("/etc/systemd/network/50-cygnus-{ifn}.netdev"),
            format!(
                "{HDR}[NetDev]\nName={ifn}\nKind=vlan\n\n[VLAN]\nId={}\n",
                v.id
            ),
        ));
        out.push(rf(
            &format!("/etc/systemd/network/50-cygnus-{ifn}.network"),
            lan_net(&ifn, &v.address, &v.dhcp, ""),
        ));
    }

    // ---- tunnels: tun device (owned by the daemon user), routes, rules,
    //      and the cygnusd instance config
    for (ti, t) in c.tunnels.iter().enumerate() {
        if !t.enabled {
            continue;
        }
        let ifn = tun_ifname(t);
        let table = 200 + ti;
        out.push(rf(
            &format!("/etc/systemd/network/50-cygnus-{ifn}.netdev"),
            format!("{HDR}[NetDev]\nName={ifn}\nKind=tun\nMTUBytes={}\n\n[Tun]\nUser=cygnus\nGroup=cygnus\n", t.mtu),
        ));
        let mut s = String::from(HDR);
        let _ = writeln!(
            s,
            "[Match]\nName={ifn}\n\n[Link]\nRequiredForOnline=no\nMTUBytes={}\n",
            t.mtu
        );
        // keep addresses/routes while the daemon signals "no carrier": the
        // kernel skips linkdown routes and traffic falls back to the WANs
        let _ = writeln!(
            s,
            "[Network]\nAddress={}\nConfigureWithoutCarrier=yes\nIgnoreCarrierLoss=yes\nIPv6AcceptRA=no\nLinkLocalAddressing=no\n",
            t.address
        );
        let _ = writeln!(s, "[Route]\nDestination=0.0.0.0/0\nTable={table}\n");
        for n in c.tunnel_subnets(&t.name) {
            let _ = writeln!(
                s,
                "[RoutingPolicyRule]\nFrom={n}\nTable={table}\nPriority=200\n"
            );
        }
        out.push(rf(
            &format!("/etc/systemd/network/50-cygnus-{ifn}.network"),
            s,
        ));

        let names: Vec<&String> = if t.wans.is_empty() {
            c.wans
                .iter()
                .filter(|w| w.enabled)
                .map(|w| &w.name)
                .collect()
        } else {
            t.wans.iter().collect()
        };
        let mut toml = String::from(HDR);
        let _ = writeln!(
            toml,
            "name = \"{}\"\nmode = \"{}\"\ntun = \"{ifn}\"\nmtu = {}",
            t.name, t.mode, t.mtu
        );
        let _ = writeln!(toml, "server = \"{}\"", t.aggregator);
        let _ = writeln!(toml, "private_key_file = \"{KEY_DIR}/{}.key\"", t.name);
        let _ = writeln!(toml, "server_public_key = \"{}\"", t.server_public_key);
        let _ = writeln!(toml, "psk_file = \"{KEY_DIR}/{}.psk\"", t.name);
        let _ = writeln!(toml, "status_file = \"/run/cygnus/{}/status.json\"", t.name);
        let _ = writeln!(toml, "metrics_listen = \"127.0.0.1:{}\"", 9610 + ti);
        let _ = writeln!(toml, "\n[fec]\nk = {}\nm = {}", t.fec_k, t.fec_m);
        for (i, w) in c.wans.iter().enumerate() {
            if !w.enabled || !names.contains(&&w.name) {
                continue;
            }
            let _ = writeln!(
                toml,
                "\n[[link]]\nid = {i}\nname = \"{}\"\ninterface = \"{}\"\nup_kbps = {}\ndown_kbps = {}\nrole = \"{}\"",
                w.name, w.interface, w.up_kbps, w.down_kbps, w.role
            );
            if let Some(p) = w.probe_interval_ms {
                let _ = writeln!(toml, "probe_interval_ms = {p}");
            }
        }
        out.push(RFile {
            path: PathBuf::from(format!("/etc/cygnus/instances/{}.toml", t.name)),
            content: toml,
            mode: 0o640,
            group_cygnus: true,
        });
    }

    out.push(rf("/etc/cygnus/rendered/firewall.nft", render_nft(c)));
    out.push(rf(
        "/etc/cygnus/rendered/netd.json",
        serde_json::to_string_pretty(&netd_config(c))? + "\n",
    ));

    // ---- alerts: msmtp
    if let Some(e) = c.alerts.email.as_ref().filter(|e| e.enabled) {
        let mut s = String::from(HDR);
        let _ = writeln!(
            s,
            "defaults\nlogfile -\ntls_trust_file /etc/ssl/certs/ca-certificates.crt"
        );
        match e.tls.as_str() {
            "starttls" => s.push_str("tls on\ntls_starttls on\n"),
            "tls" => s.push_str("tls on\ntls_starttls off\n"),
            _ => s.push_str("tls off\n"),
        }
        let _ = writeln!(
            s,
            "\naccount cygnus\nhost {}\nport {}\nfrom {}",
            e.smtp_host, e.smtp_port, e.from
        );
        if let Some(u) = &e.username {
            let _ = writeln!(
                s,
                "auth on\nuser {u}\npasswordeval cat {KEY_DIR}/smtp-password"
            );
        } else {
            s.push_str("auth off\n");
        }
        s.push_str("\naccount default : cygnus\n");
        let mut f = rf("/etc/cygnus/rendered/msmtprc", s);
        f.mode = 0o600;
        out.push(f);
        out.push(rf(
            "/etc/cygnus/rendered/alert-email",
            format!("{}\n", e.to),
        ));
    }

    // ---- unattended-upgrades reboot window
    out.push(rf(
        "/etc/apt/apt.conf.d/53cygnus-reboot",
        format!(
            "// Generated by cygnusd router (Updates settings in Cockpit)\nUnattended-Upgrade::Automatic-Reboot \"{}\";\nUnattended-Upgrade::Automatic-Reboot-Time \"{}\";\n",
            c.updates.auto_reboot, c.updates.reboot_time
        ),
    ));
    // ---- router's own resolver
    let mut r = String::from(HDR);
    for d in &c.dns {
        let _ = writeln!(r, "nameserver {d}");
    }
    out.push(rf("/etc/cygnus/rendered/resolv.conf", r));
    out.push(rf(
        "/etc/cygnus/rendered/hostname",
        format!("{}\n", c.hostname),
    ));
    Ok(out)
}

fn nft_set(items: &[String]) -> String {
    if items.is_empty() {
        String::new()
    } else {
        format!(" elements = {{ {} }};", items.join(", "))
    }
}

/// WAN load-balancing slots (20) weighted by configured downstream rate,
/// active WANs only unless none is healthy. Used by render (all healthy)
/// and by netd (actual health).
pub fn lb_slots(wans: &[(usize, u32, bool)], healthy: &[bool]) -> Vec<u32> {
    // (index, down_kbps, standby), healthy[k] for k-th entry
    let pick = |standby_ok: bool| -> Vec<(usize, u32)> {
        wans.iter()
            .zip(healthy)
            .filter(|((_, _, sb), h)| **h && (standby_ok || !*sb))
            .map(|((i, k, _), _)| (*i, (*k).max(1)))
            .collect()
    };
    let mut use_ = pick(false);
    if use_.is_empty() {
        use_ = pick(true);
    }
    if use_.is_empty() {
        // nothing healthy: spread over everything rather than blackhole
        use_ = wans.iter().map(|(i, k, _)| (*i, (*k).max(1))).collect();
    }
    let total: u64 = use_.iter().map(|x| x.1 as u64).sum();
    let n = 20usize;
    let mut slots = Vec::with_capacity(n);
    let mut acc = 0f64;
    for (i, k) in &use_ {
        acc += *k as f64 / total as f64 * n as f64;
        while (slots.len() as f64) < acc.round() && slots.len() < n {
            slots.push(0x10 + *i as u32);
        }
    }
    while slots.len() < n {
        slots.push(0x10 + use_[0].0 as u32);
    }
    // guarantee every chosen WAN at least one slot
    for (k, (i, _)) in use_.iter().enumerate() {
        if !slots.contains(&(0x10 + *i as u32)) {
            slots[(k * 7) % n] = 0x10 + *i as u32;
        }
    }
    slots
}

pub fn render_nft(c: &RouterConfig) -> String {
    let q = |s: &str| format!("\"{s}\"");
    let lan_if: Vec<String> = c.lan_ifaces().iter().map(|s| q(s)).collect();
    let mgmt_if: Vec<String> = std::iter::once((&c.lan.interface, c.lan.management))
        .map(|(i, m)| (i.clone(), m))
        .chain(c.vlans.iter().map(|v| (vlan_ifname(v), v.management)))
        .filter(|(_, m)| *m)
        .map(|(i, _)| q(&i))
        .collect();
    let wans: Vec<(usize, &Wan)> = c.enabled_wans().collect();
    let wan_if: Vec<String> = wans.iter().map(|(_, w)| q(&w.interface)).collect();
    let slots = lb_slots(
        &wans
            .iter()
            .map(|(i, w)| (*i, w.down_kbps, w.role == "standby"))
            .collect::<Vec<_>>(),
        &vec![true; wans.len()],
    );
    let slot_el: Vec<String> = slots
        .iter()
        .enumerate()
        .map(|(k, m)| format!("{k} : {m:#x}"))
        .collect();
    let mut s = String::from(HDR);
    s.push_str("# loaded by cygnus-firewall.service; netd updates @lb_slots at runtime\n");
    s.push_str("table inet cygnus\ndelete table inet cygnus\ntable ip cygnus_nat\ndelete table ip cygnus_nat\n\n");
    let _ = writeln!(s, "table inet cygnus {{");
    let _ = writeln!(s, "  set lan_ifaces {{ type ifname;{} }}", nft_set(&lan_if));
    let _ = writeln!(
        s,
        "  set mgmt_ifaces {{ type ifname;{} }}",
        nft_set(&mgmt_if)
    );
    let _ = writeln!(s, "  set wan_ifaces {{ type ifname;{} }}", nft_set(&wan_if));
    let _ = writeln!(
        s,
        "  map lb_slots {{ type mark : mark; elements = {{ {} }}; }}",
        slot_el.join(", ")
    );
    s.push_str(
        r#"
  chain input {
    type filter hook input priority filter; policy drop;
    ct state established,related accept
    ct state invalid drop
    iifname "lo" accept
    meta l4proto icmp accept
    iifname @lan_ifaces udp dport 67 accept
    iifname @mgmt_ifaces tcp dport { 22, 9090 } accept
    iifname @wan_ifaces udp sport 67 udp dport 68 accept
  }

  chain forward_filter {
    type filter hook forward priority filter; policy drop;
    ct state established,related accept
    ct state invalid drop
    iifname @lan_ifaces oifname @wan_ifaces accept
    iifname @lan_ifaces oifname "cyg-*" accept
    meta l4proto icmp iifname @lan_ifaces accept
  }

  chain forward_mss {
    type filter hook forward priority mangle; policy accept;
    oifname "cyg-*" tcp flags syn tcp option maxseg size set rt mtu
    oifname @wan_ifaces tcp flags syn tcp option maxseg size set rt mtu
  }

  # Per-flow WAN choice for traffic that is not (or no longer) tunneled.
  # The mark only matters if routing reaches the LB rules (prio 300),
  # i.e. the network has no tunnel or its tunnel's carrier is off.
  chain pre_mark {
    type filter hook prerouting priority mangle; policy accept;
    meta mark set ct mark
    meta mark != 0 return
    iifname @lan_ifaces meta mark set jhash ip saddr . ip daddr . th sport . th dport mod 20 seed 0x5eed map @lb_slots
  }

  # A flow that actually left through WAN i stays on WAN i (sticky).
  chain post_mark {
    type filter hook postrouting priority mangle; policy accept;
"#,
    );
    for (i, w) in &wans {
        let _ = writeln!(
            s,
            "    ct mark == 0 iifname @lan_ifaces oifname \"{}\" ct mark set {:#x}",
            w.interface,
            0x100 + i
        );
    }
    s.push_str("  }\n}\n\n");
    let _ = writeln!(s, "table ip cygnus_nat {{");
    let _ = writeln!(
        s,
        "  chain post {{\n    type nat hook postrouting priority srcnat;"
    );
    let _ = writeln!(s, "    oifname {{ {} }} masquerade", wan_if.join(", "));
    s.push_str("  }\n}\n");
    s
}

// ------------------------------------------------------------------- netd

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct NetdWan {
    pub index: usize,
    pub name: String,
    pub interface: String,
    pub down_kbps: u32,
    pub standby: bool,
    pub targets: Vec<Ipv4Addr>,
}
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct NetdTunnel {
    pub name: String,
    pub interface: String,
    pub subnets: Vec<String>,
}
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct NetdConfig {
    pub wans: Vec<NetdWan>,
    pub tunnels: Vec<NetdTunnel>,
}

pub fn netd_config(c: &RouterConfig) -> NetdConfig {
    NetdConfig {
        wans: c
            .enabled_wans()
            .map(|(i, w)| NetdWan {
                index: i,
                name: w.name.clone(),
                interface: w.interface.clone(),
                down_kbps: w.down_kbps,
                standby: w.role == "standby",
                targets: w.monitor_targets.clone(),
            })
            .collect(),
        tunnels: c
            .tunnels
            .iter()
            .filter(|t| t.enabled)
            .map(|t| NetdTunnel {
                name: t.name.clone(),
                interface: tun_ifname(t),
                subnets: c
                    .tunnel_subnets(&t.name)
                    .iter()
                    .map(|n| n.to_string())
                    .collect(),
            })
            .collect(),
    }
}

// ------------------------------------------------------------- apply

/// Files the renderer manages (for removing stale ones).
fn managed_path(root: &Path) -> PathBuf {
    root.join("var/lib/cygnus/managed.json")
}

fn under(root: &Path, p: &Path) -> PathBuf {
    root.join(p.strip_prefix("/").unwrap_or(p))
}

/// Write rendered files below `root` ("/" in production). Returns the list
/// of paths whose content changed (and removes files no longer rendered).
pub fn install(root: &Path, files: &[RFile]) -> Result<Vec<PathBuf>> {
    use std::os::unix::fs::PermissionsExt;
    let mut changed = Vec::new();
    let old: Vec<PathBuf> = std::fs::read_to_string(managed_path(root))
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default();
    let gid = cygnus_gid();
    for f in files {
        let p = under(root, &f.path);
        if let Some(d) = p.parent() {
            std::fs::create_dir_all(d)?;
        }
        if std::fs::read_to_string(&p).ok().as_deref() == Some(f.content.as_str()) {
            continue;
        }
        let tmp = p.with_extension("cygnus-tmp");
        std::fs::write(&tmp, &f.content)?;
        std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(f.mode))?;
        if f.group_cygnus
            && let Some(g) = gid
        {
            let c = std::ffi::CString::new(tmp.as_os_str().as_encoded_bytes()).unwrap();
            unsafe { libc::chown(c.as_ptr(), 0, g) };
        }
        std::fs::rename(&tmp, &p)?;
        changed.push(f.path.clone());
    }
    let now: Vec<PathBuf> = files.iter().map(|f| f.path.clone()).collect();
    for o in old {
        if !now.contains(&o) {
            let _ = std::fs::remove_file(under(root, &o));
            changed.push(o);
        }
    }
    let mp = managed_path(root);
    std::fs::create_dir_all(mp.parent().unwrap())?;
    std::fs::write(&mp, serde_json::to_string_pretty(&now)?)?;
    Ok(changed)
}

fn cygnus_gid() -> Option<u32> {
    let s = std::fs::read_to_string("/etc/group").ok()?;
    s.lines()
        .find(|l| l.starts_with("cygnus:"))
        .and_then(|l| l.split(':').nth(2))
        .and_then(|g| g.parse().ok())
}

fn run(cmd: &[&str]) -> Result<String> {
    let o = std::process::Command::new(cmd[0])
        .args(&cmd[1..])
        .output()
        .with_context(|| format!("run {}", cmd[0]))?;
    if !o.status.success() {
        bail!(
            "{} failed: {}",
            cmd.join(" "),
            String::from_utf8_lossy(&o.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&o.stdout).to_string())
}

/// Activate the rendered config on the running system.
fn activate(c: &RouterConfig, changed: &[PathBuf], log: &mut Vec<String>) -> Result<()> {
    let ch = |p: &str| changed.iter().any(|x| x.to_string_lossy().starts_with(p));
    // the system's own files that we feed from rendered copies
    for (src, dst) in [
        ("/etc/cygnus/rendered/resolv.conf", "/etc/resolv.conf"),
        ("/etc/cygnus/rendered/hostname", "/etc/hostname"),
    ] {
        if let Ok(s) = std::fs::read_to_string(src)
            && std::fs::read_to_string(dst).ok().as_deref() != Some(s.as_str())
        {
            // resolv.conf may be a symlink to another resolver's file
            let _ = std::fs::remove_file(dst);
            std::fs::write(dst, s)?;
        }
    }
    let _ = run(&["hostname", &c.hostname]);
    // Debian convention: the hostname resolves via a 127.0.1.1 line.
    // Without it sudo (Cockpit's admin access) warns on every use.
    if let Ok(h) = std::fs::read_to_string("/etc/hosts") {
        let want = format!("127.0.1.1\t{}", c.hostname);
        if !h.lines().any(|l| l == want) {
            let mut out: Vec<String> = h
                .lines()
                .filter(|l| !l.trim_start().starts_with("127.0.1.1"))
                .map(String::from)
                .collect();
            out.insert(1.min(out.len()), want);
            std::fs::write("/etc/hosts", out.join("\n") + "\n")?;
        }
    }
    run(&["nft", "-c", "-f", "/etc/cygnus/rendered/firewall.nft"]).context("firewall check")?;
    if run(&[
        "systemctl",
        "is-active",
        "--quiet",
        "systemd-networkd.service",
    ])
    .is_err()
    {
        run(&["systemctl", "enable", "--now", "systemd-networkd.service"])?;
        log.push("systemd-networkd enabled".into());
    }
    if ch("/etc/systemd/network") {
        run(&["networkctl", "reload"])?;
        log.push("networkd reloaded".into());
        let mut ifs: Vec<String> = c
            .wans
            .iter()
            .filter(|w| w.enabled)
            .map(|w| w.interface.clone())
            .collect();
        ifs.extend(c.lan_ifaces());
        for i in ifs {
            let _ = run(&["networkctl", "reconfigure", &i]);
        }
    }
    run(&["systemctl", "daemon-reload"])?;
    run(&["systemctl", "enable", "--now", "cygnus-firewall.service"])?;
    if ch("/etc/cygnus/rendered/firewall.nft") {
        run(&["systemctl", "restart", "cygnus-firewall.service"])?;
        log.push("firewall reloaded".into());
    }
    run(&["systemctl", "enable", "cygnus-netd.service"])?;
    run(&["systemctl", "restart", "cygnus-netd.service"])?;
    // tunnel instances
    let wanted: BTreeSet<String> = c
        .tunnels
        .iter()
        .filter(|t| t.enabled)
        .map(|t| t.name.clone())
        .collect();
    let running = run(&[
        "systemctl",
        "list-units",
        "--plain",
        "--no-legend",
        "--all",
        "cygnusd@*",
    ])
    .unwrap_or_default();
    for u in running.split_whitespace() {
        // only real tunnel instances: cygnusd@<valid tunnel name>.service
        let Some(inst) = u
            .strip_prefix("cygnusd@")
            .and_then(|x| x.strip_suffix(".service"))
        else {
            continue;
        };
        if valid_name(inst, 11) && !wanted.contains(inst) {
            let _ = run(&["systemctl", "disable", "--now", u]);
            log.push(format!("stopped tunnel {inst}"));
        }
    }
    for t in &wanted {
        let key = Path::new(KEY_DIR).join(format!("{t}.key"));
        if !key.exists() {
            log.push(format!(
                "tunnel {t}: no key yet (generate one); not started"
            ));
            continue;
        }
        let unit = format!("cygnusd@{t}.service");
        let was_active = run(&["systemctl", "is-active", "--quiet", &unit]).is_ok();
        run(&["systemctl", "enable", &unit])?;
        if !was_active
            || ch(&format!("/etc/cygnus/instances/{t}.toml"))
            || ch("/etc/systemd/network/50-cygnus-cyg-")
        {
            // deliberate restarts must not count towards the crash-loop
            // limit (StartLimitBurst), or a few quick applies fail the unit
            let _ = run(&["systemctl", "reset-failed", &unit]);
            run(&["systemctl", "restart", &unit])?;
            log.push(format!("tunnel {t} (re)started"));
        }
    }
    Ok(())
}

const PENDING: &str = "/var/lib/cygnus/pending-confirm";
const PREV: &str = "/var/lib/cygnus/router.json.prev";

/// Validate, render, install and activate `new`. Unless `confirm_secs` is 0,
/// the change is rolled back automatically unless confirmed in time (so a
/// change that cuts off the UI undoes itself).
pub fn apply(new: &RouterConfig, confirm_secs: u32) -> Result<Vec<String>> {
    new.validate()?;
    let files = render(new)?;
    let mut log = Vec::new();
    std::fs::create_dir_all(STATE_DIR)?;
    // keep the previous config for rollback
    if let Ok(prev) = std::fs::read_to_string(CONFIG)
        && !Path::new(PENDING).exists()
    {
        std::fs::write(PREV, prev)?;
    }
    write_config(new)?;
    let changed = install(Path::new("/"), &files)?;
    log.push(format!("{} file(s) changed", changed.len()));
    if let Err(e) = activate(new, &changed, &mut log) {
        log.push(format!("activation failed: {e:#}; rolling back"));
        let _ = rollback(&mut log);
        bail!("{}", log.join("\n"));
    }
    if confirm_secs > 0 && Path::new(PREV).exists() {
        std::fs::write(PENDING, format!("{}\n", now_unix() + confirm_secs as u64))?;
        let _ = run(&["systemctl", "stop", "cygnus-rollback.timer"]);
        run(&[
            "systemd-run",
            "--unit=cygnus-rollback",
            &format!("--on-active={confirm_secs}"),
            "--timer-property=AccuracySec=1s",
            "/usr/sbin/cygnusd",
            "router",
            "rollback",
        ])?;
        log.push(format!(
            "confirm within {confirm_secs}s or the previous config is restored"
        ));
    } else {
        let _ = std::fs::remove_file(PENDING);
    }
    Ok(log)
}

pub fn confirm() -> Result<()> {
    let _ = run(&["systemctl", "stop", "cygnus-rollback.timer"]);
    let _ = std::fs::remove_file(PENDING);
    let _ = std::fs::remove_file(PREV);
    Ok(())
}

pub fn rollback(log: &mut Vec<String>) -> Result<()> {
    let prev = std::fs::read_to_string(PREV).context("no previous config to roll back to")?;
    let c: RouterConfig = serde_json::from_str(&prev)?;
    write_config(&c)?;
    let files = render(&c)?;
    let changed = install(Path::new("/"), &files)?;
    activate(&c, &changed, log)?;
    let _ = std::fs::remove_file(PENDING);
    let _ = std::fs::remove_file(PREV);
    log.push("rolled back to the previous configuration".into());
    let _ = std::process::Command::new("/usr/lib/cygnus/alert")
        .arg("configuration change was not confirmed and has been rolled back")
        .status();
    Ok(())
}

fn write_config(c: &RouterConfig) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::create_dir_all("/etc/cygnus")?;
    let tmp = format!("{CONFIG}.tmp");
    std::fs::write(&tmp, serde_json::to_string_pretty(c)? + "\n")?;
    std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o644))?;
    std::fs::rename(tmp, CONFIG)?;
    Ok(())
}

fn now_unix() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Generate the tunnel's key pair (and PSK) if missing; returns the public
/// key (what the aggregator needs).
pub fn genkey(tunnel: &str, force: bool) -> Result<String> {
    use std::os::unix::fs::PermissionsExt;
    if !valid_name(tunnel, 11) {
        bail!("bad tunnel name");
    }
    std::fs::create_dir_all(KEY_DIR)?;
    let key = Path::new(KEY_DIR).join(format!("{tunnel}.key"));
    let psk = Path::new(KEY_DIR).join(format!("{tunnel}.psk"));
    let gid = cygnus_gid();
    for p in [&key, &psk] {
        if p.exists() && !force {
            continue;
        }
        // a fresh X25519 private key; for the PSK any 32 random bytes do
        let (k, _) = crate::crypto::generate_keypair()?;
        std::fs::write(p, crate::crypto::b64e(&k) + "\n")?;
        std::fs::set_permissions(p, std::fs::Permissions::from_mode(0o640))?;
        if let Some(g) = gid {
            let c = std::ffi::CString::new(p.as_os_str().as_encoded_bytes()).unwrap();
            unsafe { libc::chown(c.as_ptr(), 0, g) };
        }
    }
    let k = crate::config::read_key_file(&key)?;
    Ok(crate::crypto::b64e(&crate::crypto::public_from_private(
        &k,
    )?))
}

/// Server-side config for a tunnel (what to install on the aggregator).
pub fn agg_snippet(c: &RouterConfig, tunnel: &str) -> Result<String> {
    let ti = c
        .tunnel_index(tunnel)
        .ok_or_else(|| anyhow!("no tunnel {tunnel}"))?;
    let t = &c.tunnels[ti];
    let key = crate::config::read_key_file(&Path::new(KEY_DIR).join(format!("{tunnel}.key")))
        .context("generate the tunnel key first")?;
    let pubk = crate::crypto::b64e(&crate::crypto::public_from_private(&key)?);
    let psk = std::fs::read_to_string(Path::new(KEY_DIR).join(format!("{tunnel}.psk")))
        .unwrap_or_default();
    let port = t.aggregator.rsplit(':').next().unwrap_or("51900");
    let ta = Cidr::parse(&t.address)?;
    let peer = Ipv4Addr::from(u32::from(ta.addr) ^ 3); // the other host of the /30
    let subnets: Vec<String> = c
        .tunnel_subnets(tunnel)
        .iter()
        .map(|n| n.to_string())
        .collect();
    Ok(format!(
        "sudo cygnusd agg-setup --name {tunnel} --port {port} --address {peer}/{len} \\\n  \
         --client-key {pubk} --psk {psk} \\\n  --mtu {mtu} --metrics-port {mport} --routes {subs}\n",
        psk = psk.trim(),
        mtu = t.mtu,
        mport = 9610 + ti,
        len = ta.len,
        subs = if subnets.is_empty() {
            "none".into()
        } else {
            subnets.join(",")
        },
    ))
}

/// Aggregator side: create/update one instance from the command printed by
/// the router UI ("Aggregator config"). Writes config, keys, network file,
/// installs the NAT rules and (re)starts cygnus-agg@<name>. Returns the
/// server public key to paste into the router.
pub fn agg_setup(args: &[String]) -> Result<String> {
    use std::os::unix::fs::PermissionsExt;
    let get = |k: &str| -> Option<String> {
        args.iter()
            .position(|a| a == k)
            .and_then(|i| args.get(i + 1))
            .cloned()
    };
    let need = |k: &str| get(k).ok_or_else(|| anyhow!("missing {k}"));
    let name = need("--name")?;
    if !valid_name(&name, 11) {
        bail!("--name: 1-11 of [a-z0-9-]");
    }
    let port: u16 = need("--port")?.parse().context("--port")?;
    let addr = Cidr::parse(&need("--address")?)?;
    let ckey = need("--client-key")?;
    crate::crypto::b64d(&ckey).context("--client-key")?;
    let psk = need("--psk")?;
    crate::crypto::b64d(&psk).context("--psk")?;
    let mtu: u16 = get("--mtu").unwrap_or_else(|| "1380".into()).parse()?;
    let mport: u16 = get("--metrics-port")
        .unwrap_or_else(|| "9610".into())
        .parse()?;
    let routes: Vec<Cidr> = match get("--routes").as_deref() {
        None | Some("none") => Vec::new(),
        Some(r) => r.split(',').map(Cidr::parse).collect::<Result<_>>()?,
    };
    let dir = Path::new("/etc/cygnus");
    let kd = dir.join("keys");
    std::fs::create_dir_all(&kd)?;
    let gid = cygnus_gid();
    let own = |p: &Path, mode: u32| -> Result<()> {
        std::fs::set_permissions(p, std::fs::Permissions::from_mode(mode))?;
        if let Some(g) = gid {
            let c = std::ffi::CString::new(p.as_os_str().as_encoded_bytes()).unwrap();
            unsafe { libc::chown(c.as_ptr(), 0, g) };
        }
        Ok(())
    };
    own(&kd, 0o750)?;
    let skey = kd.join(format!("{name}-server.key"));
    if !skey.exists() {
        let (k, _) = crate::crypto::generate_keypair()?;
        std::fs::write(&skey, crate::crypto::b64e(&k) + "\n")?;
    }
    own(&skey, 0o640)?;
    let pskf = kd.join(format!("{name}.psk"));
    std::fs::write(&pskf, psk.clone() + "\n")?;
    own(&pskf, 0o640)?;
    // keep previously accepted client keys (rotation): merge, newest first
    let conf = dir.join(format!("{name}.toml"));
    let mut keys = vec![ckey.clone()];
    if let Ok(old) = crate::config::ServerConfig::load(&conf) {
        for k in old.client_public_keys {
            if !keys.contains(&k) && get("--replace-keys").is_none() {
                keys.push(k);
            }
        }
    }
    let toml = format!(
        "# written by cygnusd agg-setup\nname = \"{name}\"\nlisten = \"0.0.0.0:{port}\"\ntun = \"cygs-{name}\"\nmtu = {mtu}\n\
         private_key_file = \"{}\"\nclient_public_keys = [{}]\npsk_file = \"{}\"\n\
         status_file = \"/run/cygnus/{name}/status.json\"\nmetrics_listen = \"127.0.0.1:{mport}\"\n",
        skey.display(),
        keys.iter()
            .map(|k| format!("\"{k}\""))
            .collect::<Vec<_>>()
            .join(", "),
        pskf.display()
    );
    std::fs::write(&conf, toml)?;
    own(&conf, 0o640)?;
    crate::config::ServerConfig::load(&conf)?;
    let rs: Vec<String> = routes.iter().map(|r| r.network().to_string()).collect();
    std::fs::write(
        dir.join(format!("{name}.net")),
        format!("ADDRESS={addr}\nROUTES=\"{}\"\n", rs.join(" ")),
    )?;
    let _ = run(&["nft", "-f", "/usr/share/cygnus/aggregator.nft"]);
    let unit = format!("cygnus-agg@{name}.service");
    run(&["systemctl", "enable", &unit])?;
    let _ = run(&["systemctl", "reset-failed", &unit]);
    run(&["systemctl", "restart", &unit])?;
    let k = crate::config::read_key_file(&skey)?;
    Ok(crate::crypto::b64e(&crate::crypto::public_from_private(
        &k,
    )?))
}

/// Physical/ethernet-like interfaces, for the UI's dropdowns.
/// `ip -j link` output (netlink: always this network namespace, unlike
/// sysfs inside containers).
fn ip_links(dev: Option<&str>) -> Vec<serde_json::Value> {
    let mut a = vec!["-j", "link", "show"];
    if let Some(d) = dev {
        a.extend(["dev", d]);
    }
    std::process::Command::new("ip")
        .args(&a)
        .stderr(std::process::Stdio::null())
        .output()
        .ok()
        .and_then(|o| serde_json::from_slice::<Vec<serde_json::Value>>(&o.stdout).ok())
        .unwrap_or_default()
}

/// One link's netlink info (operstate, flags, ...), if it exists.
pub fn link_info(iface: &str) -> Option<serde_json::Value> {
    ip_links(Some(iface)).into_iter().next()
}

/// Ethernet interfaces, for the UI's dropdowns.
pub fn list_interfaces() -> Vec<serde_json::Value> {
    let mut v: Vec<serde_json::Value> = ip_links(None)
        .into_iter()
        .filter(|l| l["link_type"].as_str() == Some("ether"))
        .filter_map(|l| {
            let n = l["ifname"].as_str()?.to_string();
            if n.starts_with("cyg") || n.starts_with("vlan") {
                return None;
            }
            let up = l["flags"]
                .as_array()
                .is_some_and(|f| f.iter().any(|x| x.as_str() == Some("LOWER_UP")));
            let speed = std::fs::read_to_string(format!("/sys/class/net/{n}/speed"))
                .ok()
                .and_then(|s| s.trim().parse::<i64>().ok());
            Some(serde_json::json!({
                "name": n, "mac": l["address"], "carrier": up,
                "speed_mbps": speed, "operstate": l["operstate"],
            }))
        })
        .collect();
    v.sort_by(|a, b| a["name"].as_str().cmp(&b["name"].as_str()));
    v
}

/// Everything the UI's overview needs in one call.
pub fn status() -> serde_json::Value {
    let cfg = std::fs::read_to_string(CONFIG)
        .ok()
        .and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok());
    let mut tunnels = serde_json::Map::new();
    if let Some(ts) = cfg.as_ref().and_then(|c| c["tunnels"].as_array()) {
        for t in ts {
            let n = t["name"].as_str().unwrap_or("");
            let st = std::fs::read_to_string(format!("/run/cygnus/{n}/status.json"))
                .ok()
                .and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok());
            let active = run(&["systemctl", "is-active", &format!("cygnusd@{n}.service")])
                .map(|s| s.trim().to_string())
                .unwrap_or_else(|_| "inactive".into());
            let has_key = Path::new(KEY_DIR).join(format!("{n}.key")).exists();
            tunnels.insert(
                n.into(),
                serde_json::json!({"service": active, "status": st, "has_key": has_key}),
            );
        }
    }
    let read_json = |p: &str| {
        std::fs::read_to_string(p)
            .ok()
            .and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok())
    };
    let alerts: Vec<String> = std::fs::read_to_string("/var/lib/cygnus/alerts.log")
        .unwrap_or_default()
        .lines()
        .rev()
        .take(20)
        .map(String::from)
        .collect();
    let pending = std::fs::read_to_string(PENDING)
        .ok()
        .and_then(|s| s.trim().parse::<u64>().ok())
        .map(|t| t.saturating_sub(now_unix()));
    serde_json::json!({
        "tunnels": tunnels,
        "netd": read_json("/run/cygnus/netd.json"),
        "compat": read_json("/var/lib/cygnus/compat.json"),
        "alerts": alerts,
        "pending_confirm_s": pending,
        "smtp_password_set": Path::new(KEY_DIR).join("smtp-password").exists(),
        "interfaces": list_interfaces(),
        "version": env!("CARGO_PKG_VERSION"),
    })
}

/// Example config used when /etc/cygnus/router.json doesn't exist yet.
pub fn default_config() -> RouterConfig {
    serde_json::from_str(include_str!("../../packaging/router/router.example.json"))
        .expect("bundled example config parses")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg() -> RouterConfig {
        default_config()
    }

    #[test]
    fn example_validates_and_renders() {
        let c = cfg();
        c.validate().unwrap();
        let f = render(&c).unwrap();
        let get = |p: &str| {
            f.iter()
                .find(|x| x.path == Path::new(p))
                .map(|x| x.content.clone())
        };
        let wan0 = get("/etc/systemd/network/50-cygnus-wan-fiber.network").unwrap();
        assert!(wan0.contains("RouteTable=100"));
        assert!(wan0.contains("OutgoingInterface=enp1s0"));
        let tun = get("/etc/systemd/network/50-cygnus-cyg-work.network").unwrap();
        assert!(tun.contains("IgnoreCarrierLoss=yes"));
        assert!(tun.contains("From=10.10.20.0/24"));
        let inst = get("/etc/cygnus/instances/work.toml").unwrap();
        let parsed: crate::config::ClientConfig = toml::from_str(&inst).unwrap();
        parsed.validate().unwrap();
        assert_eq!(parsed.links.len(), 3);
        let nft = get("/etc/cygnus/rendered/firewall.nft").unwrap();
        assert!(nft.contains("masquerade"));
        assert!(nft.contains("lb_slots"));
    }

    #[test]
    fn rejects_bad_configs() {
        let mut c = cfg();
        c.vlans[0].address = "192.168.1.5/24".into(); // overlaps LAN
        assert!(c.validate().unwrap_err().to_string().contains("overlaps"));
        let mut c = cfg();
        c.vlans[0].tunnel = Some("nope".into());
        assert!(c.validate().is_err());
        let mut c = cfg();
        c.wans[1].interface = c.wans[0].interface.clone();
        assert!(c.validate().is_err());
        let mut c = cfg();
        c.tunnels[0].aggregator = "x\"; evil".into();
        assert!(c.validate().is_err());
        let mut c = cfg();
        c.alerts.email = Some(Email {
            enabled: true,
            to: "me@example.net".into(),
            from: "router@example.net".into(),
            smtp_host: "smtp.example.net".into(),
            smtp_port: 587,
            tls: "starttls".into(),
            username: Some("router".into()),
        });
        c.validate().unwrap();
        let rc = render(&c).unwrap();
        let m = rc.iter().find(|f| f.path.ends_with("msmtprc")).unwrap();
        assert_eq!(m.mode, 0o600);
        assert!(m.content.contains("tls_starttls on") && m.content.contains("passwordeval"));
        c.alerts.email.as_mut().unwrap().to = "a@b\nBcc: x".into();
        assert!(c.validate().is_err());
        let mut c = cfg();
        c.updates.reboot_time = "25:00".into();
        assert!(c.validate().is_err());
        let mut c = cfg();
        c.lan.interface = c.wans[0].interface.clone();
        assert!(c.validate().is_err());
    }

    #[test]
    fn slots_weighted_and_health_aware() {
        let w = [
            (0, 500_000, false),
            (1, 100_000, false),
            (2, 300_000, false),
        ];
        let s = lb_slots(&w, &[true, true, true]);
        assert_eq!(s.len(), 20);
        let n = |m: u32| s.iter().filter(|&&x| x == m).count();
        assert!(
            n(0x10) > n(0x12) && n(0x12) > n(0x11) && n(0x11) >= 1,
            "{s:?}"
        );
        let s = lb_slots(&w, &[false, true, true]);
        assert_eq!(s.iter().filter(|&&x| x == 0x10).count(), 0);
        // standby only when no active is healthy
        let w2 = [(0, 500_000, false), (1, 100_000, true)];
        assert!(lb_slots(&w2, &[true, true]).iter().all(|&x| x == 0x10));
        assert!(lb_slots(&w2, &[false, true]).iter().all(|&x| x == 0x11));
        // nothing healthy: don't blackhole
        assert!(!lb_slots(&w2, &[false, false]).is_empty());
    }

    #[test]
    fn install_tracks_and_removes_stale_files() {
        let d = std::env::temp_dir().join(format!("cyg-render-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        let c = cfg();
        let f = render(&c).unwrap();
        let ch = install(&d, &f).unwrap();
        assert_eq!(ch.len(), f.len());
        assert!(install(&d, &f).unwrap().is_empty(), "idempotent");
        let mut c2 = c.clone();
        c2.vlans.clear();
        c2.tunnels[0].enabled = false;
        c2.lan.tunnel = None;
        let f2 = render(&c2).unwrap();
        install(&d, &f2).unwrap();
        assert!(
            !d.join("etc/systemd/network/50-cygnus-vlan20.network")
                .exists()
        );
        assert!(!d.join("etc/cygnus/instances/work.toml").exists());
        let _ = std::fs::remove_dir_all(&d);
    }
}
