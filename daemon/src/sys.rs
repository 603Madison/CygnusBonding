//! Linux system glue: tun device and per-WAN UDP sockets.
//!
//! Least privilege: the tun device is pre-created by the service manager
//! (`ip tuntap add ... user cygnus`), so attaching to it needs no
//! capability. SO_BINDTODEVICE has not required CAP_NET_RAW since Linux 5.7
//! for a socket that isn't already bound to a device, so the daemon runs
//! with an empty capability set.

use anyhow::{Context, Result, bail};
use std::fs::{File, OpenOptions};
use std::io::{Read, Write};
use std::net::{SocketAddr, UdpSocket};
use std::os::fd::{AsRawFd, FromRawFd};

const IFF_TUN: libc::c_short = 0x0001;
const IFF_NO_PI: libc::c_short = 0x1000;
const TUNSETIFF: libc::c_ulong = 0x400454ca;

#[repr(C)]
struct IfReq {
    name: [u8; 16],
    flags: libc::c_short,
    _pad: [u8; 22],
}

pub struct Tun {
    f: File,
}

impl Tun {
    pub fn open(name: &str) -> Result<Tun> {
        if name.len() >= 16 {
            bail!("tun name too long");
        }
        let f = OpenOptions::new()
            .read(true)
            .write(true)
            .open("/dev/net/tun")
            .context("open /dev/net/tun")?;
        let mut req = IfReq {
            name: [0; 16],
            flags: IFF_TUN | IFF_NO_PI,
            _pad: [0; 22],
        };
        req.name[..name.len()].copy_from_slice(name.as_bytes());
        let r = unsafe { libc::ioctl(f.as_raw_fd(), TUNSETIFF as _, &mut req) };
        if r < 0 {
            return Err(std::io::Error::last_os_error()).with_context(|| {
                format!("TUNSETIFF {name} (pre-create it with `ip tuntap add {name} mode tun user <daemon user>`)")
            });
        }
        Ok(Tun { f })
    }
    pub fn try_clone(&self) -> Result<Tun> {
        Ok(Tun {
            f: self.f.try_clone()?,
        })
    }
    /// Set the tun device's carrier (TUNSETCARRIER, Linux >= 5.0). Works
    /// without capabilities on a device we're attached to. With carrier
    /// off, routes via this device become "linkdown" and are skipped
    /// (net.ipv4.conf.*.ignore_routes_with_linkdown=1), so policy routing
    /// falls through to the WAN load-balancing rules.
    pub fn set_carrier(&self, on: bool) -> std::io::Result<()> {
        const TUNSETCARRIER: libc::c_ulong = 0x400454e2;
        let v: libc::c_int = on as libc::c_int;
        let r = unsafe { libc::ioctl(self.f.as_raw_fd(), TUNSETCARRIER as _, &v) };
        if r < 0 {
            Err(std::io::Error::last_os_error())
        } else {
            Ok(())
        }
    }
    pub fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        self.f.read(buf)
    }
    pub fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.f.write(buf)
    }
}

fn setsockopt_int(fd: i32, level: i32, opt: i32, v: i32) -> std::io::Result<()> {
    let r = unsafe {
        libc::setsockopt(
            fd,
            level,
            opt,
            &v as *const i32 as *const libc::c_void,
            std::mem::size_of::<i32>() as u32,
        )
    };
    if r < 0 {
        Err(std::io::Error::last_os_error())
    } else {
        Ok(())
    }
}

fn set_buffers(fd: i32) {
    // Best effort: capped by net.core.{r,w}mem_max (the package raises it).
    let _ = setsockopt_int(fd, libc::SOL_SOCKET, libc::SO_RCVBUF, 8 << 20);
    let _ = setsockopt_int(fd, libc::SOL_SOCKET, libc::SO_SNDBUF, 8 << 20);
}

/// UDP socket for one WAN link: bound to `iface` (SO_BINDTODEVICE) and/or
/// a source address, connected to the aggregator.
pub fn link_socket(
    iface: Option<&str>,
    bind_addr: Option<std::net::IpAddr>,
    remote: SocketAddr,
) -> Result<UdpSocket> {
    let domain = if remote.is_ipv4() {
        libc::AF_INET
    } else {
        libc::AF_INET6
    };
    let fd = unsafe {
        libc::socket(
            domain,
            libc::SOCK_DGRAM | libc::SOCK_CLOEXEC,
            libc::IPPROTO_UDP,
        )
    };
    if fd < 0 {
        return Err(std::io::Error::last_os_error()).context("socket");
    }
    let sock = unsafe { UdpSocket::from_raw_fd(fd) };
    if let Some(i) = iface {
        let r = unsafe {
            libc::setsockopt(
                fd,
                libc::SOL_SOCKET,
                libc::SO_BINDTODEVICE,
                i.as_ptr() as *const libc::c_void,
                i.len() as u32,
            )
        };
        if r < 0 {
            return Err(std::io::Error::last_os_error())
                .with_context(|| format!("SO_BINDTODEVICE {i}"));
        }
    }
    set_buffers(fd);
    // Don't fragment: we size the tun MTU so tunnel packets fit the path.
    if remote.is_ipv4() {
        let _ = setsockopt_int(
            fd,
            libc::IPPROTO_IP,
            libc::IP_MTU_DISCOVER,
            libc::IP_PMTUDISC_DO,
        );
    }
    let local: SocketAddr = match (bind_addr, remote) {
        (Some(a), _) => SocketAddr::new(a, 0),
        (None, SocketAddr::V4(_)) => "0.0.0.0:0".parse().unwrap(),
        (None, SocketAddr::V6(_)) => "[::]:0".parse().unwrap(),
    };
    let (sa, len) = sockaddr(local);
    let r = unsafe { libc::bind(fd, &sa as *const _ as *const libc::sockaddr, len) };
    if r < 0 {
        return Err(std::io::Error::last_os_error()).with_context(|| format!("bind {local}"));
    }
    sock.connect(remote).context("connect")?;
    Ok(sock)
}

fn sockaddr(a: SocketAddr) -> (libc::sockaddr_storage, libc::socklen_t) {
    let mut ss: libc::sockaddr_storage = unsafe { std::mem::zeroed() };
    match a {
        SocketAddr::V4(v) => {
            let sin = libc::sockaddr_in {
                sin_family: libc::AF_INET as u16,
                sin_port: v.port().to_be(),
                sin_addr: libc::in_addr {
                    s_addr: u32::from_ne_bytes(v.ip().octets()),
                },
                sin_zero: [0; 8],
            };
            unsafe { std::ptr::write(&mut ss as *mut _ as *mut libc::sockaddr_in, sin) };
            (ss, std::mem::size_of::<libc::sockaddr_in>() as u32)
        }
        SocketAddr::V6(v) => {
            let sin6 = libc::sockaddr_in6 {
                sin6_family: libc::AF_INET6 as u16,
                sin6_port: v.port().to_be(),
                sin6_flowinfo: 0,
                sin6_addr: libc::in6_addr {
                    s6_addr: v.ip().octets(),
                },
                sin6_scope_id: v.scope_id(),
            };
            unsafe { std::ptr::write(&mut ss as *mut _ as *mut libc::sockaddr_in6, sin6) };
            (ss, std::mem::size_of::<libc::sockaddr_in6>() as u32)
        }
    }
}

pub fn server_socket(listen: SocketAddr) -> Result<UdpSocket> {
    let s = UdpSocket::bind(listen).with_context(|| format!("bind {listen}"))?;
    set_buffers(s.as_raw_fd());
    Ok(s)
}

/// Effective capabilities of this process (for the startup log line).
pub fn cap_eff() -> String {
    std::fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|s| {
            s.lines()
                .find(|l| l.starts_with("CapEff:"))
                .map(|l| l[7..].trim().to_string())
        })
        .unwrap_or_else(|| "?".into())
}

/// Minimal sd_notify(3): READY=1 / WATCHDOG=1 / STATUS=... to systemd.
/// No-op when not started by systemd with Type=notify.
pub fn sd_notify(msg: &str) {
    use std::os::linux::net::SocketAddrExt;
    use std::os::unix::net::{SocketAddr as UnixAddr, UnixDatagram};
    let Ok(path) = std::env::var("NOTIFY_SOCKET") else {
        return;
    };
    let Ok(s) = UnixDatagram::unbound() else {
        return;
    };
    let addr = if let Some(abs) = path.strip_prefix('@') {
        UnixAddr::from_abstract_name(abs.as_bytes())
    } else {
        UnixAddr::from_pathname(&path)
    };
    if let Ok(a) = addr {
        let _ = s.send_to_addr(msg.as_bytes(), &a);
    }
}

/// Watchdog interval requested by systemd (WATCHDOG_USEC), if any.
pub fn watchdog_interval() -> Option<std::time::Duration> {
    let us: u64 = std::env::var("WATCHDOG_USEC").ok()?.parse().ok()?;
    if let Ok(pid) = std::env::var("WATCHDOG_PID")
        && pid.parse::<u32>().ok()? != std::process::id()
    {
        return None;
    }
    Some(std::time::Duration::from_micros(us / 2))
}

/// Ask for the destination address of each received datagram (IP_PKTINFO),
/// so a server bound to 0.0.0.0 can reply *from* the address the client
/// talked to. Without it a multi-addressed host replies from whatever the
/// routing table picks and connected client sockets drop the reply.
pub fn enable_pktinfo(s: &UdpSocket) -> std::io::Result<()> {
    setsockopt_int(s.as_raw_fd(), libc::IPPROTO_IP, libc::IP_PKTINFO, 1)
}

/// recvmsg returning (len, source, local destination address).
pub fn recv_with_dst(
    s: &UdpSocket,
    buf: &mut [u8],
) -> std::io::Result<(usize, SocketAddr, Option<std::net::Ipv4Addr>)> {
    let mut src: libc::sockaddr_storage = unsafe { std::mem::zeroed() };
    let mut iov = libc::iovec {
        iov_base: buf.as_mut_ptr() as *mut libc::c_void,
        iov_len: buf.len(),
    };
    let mut cbuf = [0u64; 16];
    let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
    msg.msg_name = &mut src as *mut _ as *mut libc::c_void;
    msg.msg_namelen = std::mem::size_of::<libc::sockaddr_storage>() as u32;
    msg.msg_iov = &mut iov;
    msg.msg_iovlen = 1;
    msg.msg_control = cbuf.as_mut_ptr() as *mut libc::c_void;
    msg.msg_controllen = std::mem::size_of_val(&cbuf) as _;
    let n = unsafe { libc::recvmsg(s.as_raw_fd(), &mut msg, 0) };
    if n < 0 {
        return Err(std::io::Error::last_os_error());
    }
    let mut dst = None;
    unsafe {
        let mut c = libc::CMSG_FIRSTHDR(&msg);
        while !c.is_null() {
            if (*c).cmsg_level == libc::IPPROTO_IP && (*c).cmsg_type == libc::IP_PKTINFO {
                let pi = libc::CMSG_DATA(c) as *const libc::in_pktinfo;
                let a = std::ptr::read_unaligned(pi).ipi_addr.s_addr;
                dst = Some(std::net::Ipv4Addr::from(u32::from_be(a)));
            }
            c = libc::CMSG_NXTHDR(&msg, c);
        }
    }
    let from = match src.ss_family as i32 {
        libc::AF_INET => {
            let a = unsafe { &*(&src as *const _ as *const libc::sockaddr_in) };
            SocketAddr::new(
                std::net::Ipv4Addr::from(u32::from_be(a.sin_addr.s_addr)).into(),
                u16::from_be(a.sin_port),
            )
        }
        libc::AF_INET6 => {
            let a = unsafe { &*(&src as *const _ as *const libc::sockaddr_in6) };
            SocketAddr::new(
                std::net::Ipv6Addr::from(a.sin6_addr.s6_addr).into(),
                u16::from_be(a.sin6_port),
            )
        }
        _ => return Err(std::io::Error::other("unknown address family")),
    };
    Ok((n as usize, from, dst))
}

/// sendto with an explicit IPv4 source address (IP_PKTINFO ipi_spec_dst).
pub fn send_from(
    s: &UdpSocket,
    buf: &[u8],
    to: SocketAddr,
    src: Option<std::net::Ipv4Addr>,
) -> std::io::Result<usize> {
    let (Some(src), SocketAddr::V4(_)) = (src, to) else {
        return s.send_to(buf, to);
    };
    let (sa, salen) = sockaddr(to);
    let mut iov = libc::iovec {
        iov_base: buf.as_ptr() as *mut libc::c_void,
        iov_len: buf.len(),
    };
    let mut cbuf = [0u64; 8];
    let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
    msg.msg_name = &sa as *const _ as *mut libc::c_void;
    msg.msg_namelen = salen;
    msg.msg_iov = &mut iov;
    msg.msg_iovlen = 1;
    msg.msg_control = cbuf.as_mut_ptr() as *mut libc::c_void;
    msg.msg_controllen =
        unsafe { libc::CMSG_SPACE(std::mem::size_of::<libc::in_pktinfo>() as u32) } as _;
    unsafe {
        let c = libc::CMSG_FIRSTHDR(&msg);
        (*c).cmsg_level = libc::IPPROTO_IP;
        (*c).cmsg_type = libc::IP_PKTINFO;
        (*c).cmsg_len = libc::CMSG_LEN(std::mem::size_of::<libc::in_pktinfo>() as u32) as _;
        let pi = libc::in_pktinfo {
            ipi_ifindex: 0,
            ipi_spec_dst: libc::in_addr {
                s_addr: u32::from(src).to_be(),
            },
            ipi_addr: libc::in_addr { s_addr: 0 },
        };
        std::ptr::write_unaligned(libc::CMSG_DATA(c) as *mut libc::in_pktinfo, pi);
    }
    let n = unsafe { libc::sendmsg(s.as_raw_fd(), &msg, 0) };
    if n < 0 {
        Err(std::io::Error::last_os_error())
    } else {
        Ok(n as usize)
    }
}

/// IP addresses currently assigned to `iface` (getifaddrs: netlink-backed,
/// correct in any network namespace).
pub fn iface_addrs(iface: &str) -> Vec<std::net::IpAddr> {
    let mut out = Vec::new();
    let mut head: *mut libc::ifaddrs = std::ptr::null_mut();
    if unsafe { libc::getifaddrs(&mut head) } != 0 {
        return out;
    }
    let mut p = head;
    while !p.is_null() {
        let ifa = unsafe { &*p };
        p = ifa.ifa_next;
        if ifa.ifa_addr.is_null() || ifa.ifa_name.is_null() {
            continue;
        }
        let name = unsafe { std::ffi::CStr::from_ptr(ifa.ifa_name) };
        if name.to_bytes() != iface.as_bytes() {
            continue;
        }
        match unsafe { (*ifa.ifa_addr).sa_family } as i32 {
            libc::AF_INET => {
                let a = unsafe { &*(ifa.ifa_addr as *const libc::sockaddr_in) };
                out.push(std::net::Ipv4Addr::from(u32::from_be(a.sin_addr.s_addr)).into());
            }
            libc::AF_INET6 => {
                let a = unsafe { &*(ifa.ifa_addr as *const libc::sockaddr_in6) };
                out.push(std::net::Ipv6Addr::from(a.sin6_addr.s6_addr).into());
            }
            _ => {}
        }
    }
    unsafe { libc::freeifaddrs(head) };
    out
}
