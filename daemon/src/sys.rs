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
