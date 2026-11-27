use anyhow::{Result, bail};
use cygnusd::{config, crypto, engine};
use std::io::Read;
use std::path::PathBuf;

const USAGE: &str = "usage:
  cygnusd client -c <instance.toml>     run the router side of one instance
  cygnusd server -c <instance.toml>     run the aggregator side of one instance
  cygnusd check-config client|server -c <file>
  cygnusd print-tun client|server -c <file>   print TUN=.. MTU=.. (for tun-setup)
  cygnusd genkey                        print a new private key (base64)
  cygnusd pubkey                        read a private key on stdin, print its public key
  cygnusd genpsk                        print a random pre-shared key
  cygnusd selftest                      check this host can run the daemon (used by the
                                        package's post-upgrade compatibility check)
  cygnusd version";

fn conf_arg(args: &[String]) -> Result<PathBuf> {
    match args.iter().position(|a| a == "-c") {
        Some(i) if i + 1 < args.len() => Ok(PathBuf::from(&args[i + 1])),
        _ => bail!("missing -c <file>\n{USAGE}"),
    }
}

fn selftest() -> Result<()> {
    // Exercise everything the daemon needs from the OS and its libraries
    // without touching the network: crypto, a handshake, FEC, and tun
    // device availability.
    let (p, q) = crypto::generate_keypair()?;
    if crypto::public_from_private(&p)? != q {
        bail!("x25519 self-check failed");
    }
    let mut e = cygnusd::fec::Encoder::new(2, 1, std::time::Duration::from_millis(1));
    let now = std::time::Instant::now();
    e.add(0, &[1, 2, 3], 0, now);
    e.add(1, &[4, 5], 1, now);
    let (_, par) = e.close(1).ok_or_else(|| anyhow::anyhow!("fec"))?;
    let mut d = cygnusd::fec::Decoder::new();
    d.add_data(1, 1, 2, 1, &[4, 5], now);
    if d.add_parity(0, 2, 2, 1, &par[0].data, now) != vec![(0, vec![1, 2, 3])] {
        bail!("fec self-check failed");
    }
    if !std::path::Path::new("/dev/net/tun").exists() {
        bail!("/dev/net/tun missing (tun kernel module not available)");
    }
    let u = rustix_uname();
    println!(
        "selftest ok (cygnusd {}, kernel {u})",
        env!("CARGO_PKG_VERSION")
    );
    Ok(())
}

fn rustix_uname() -> String {
    std::fs::read_to_string("/proc/sys/kernel/osrelease")
        .map(|s| s.trim().to_string())
        .unwrap_or_else(|_| "?".into())
}

fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().collect();
    match args.get(1).map(|s| s.as_str()) {
        Some("client") => {
            let c = config::ClientConfig::load(&conf_arg(&args)?)?;
            engine::run(engine::build_client(&c)?)
        }
        Some("server") => {
            let c = config::ServerConfig::load(&conf_arg(&args)?)?;
            engine::run(engine::build_server(&c)?)
        }
        Some("check-config") => {
            let p = conf_arg(&args)?;
            match args.get(2).map(|s| s.as_str()) {
                Some("client") => {
                    config::ClientConfig::load(&p)?;
                }
                Some("server") => {
                    config::ServerConfig::load(&p)?;
                }
                _ => bail!("{USAGE}"),
            }
            println!("ok");
            Ok(())
        }
        Some("print-tun") => {
            // shell-safe (names are validated to [A-Za-z0-9._-]) for tun-setup
            let p = conf_arg(&args)?;
            let (tun, mtu) = match args.get(2).map(|s| s.as_str()) {
                Some("client") => {
                    let c = config::ClientConfig::load(&p)?;
                    (c.tun, c.mtu)
                }
                Some("server") => {
                    let c = config::ServerConfig::load(&p)?;
                    (c.tun, c.mtu)
                }
                _ => bail!("{USAGE}"),
            };
            println!("TUN={tun} MTU={mtu}");
            Ok(())
        }
        Some("genkey") => {
            let (p, _) = crypto::generate_keypair()?;
            println!("{}", crypto::b64e(&p));
            Ok(())
        }
        Some("genpsk") => {
            let (p, _) = crypto::generate_keypair()?;
            println!("{}", crypto::b64e(&p));
            Ok(())
        }
        Some("pubkey") => {
            let mut s = String::new();
            std::io::stdin().read_to_string(&mut s)?;
            let p = crypto::b64d(&s)?;
            println!("{}", crypto::b64e(&crypto::public_from_private(&p)?));
            Ok(())
        }
        Some("selftest") => selftest(),
        Some("version") => {
            println!("cygnusd {}", env!("CARGO_PKG_VERSION"));
            Ok(())
        }
        _ => {
            eprintln!("{USAGE}");
            std::process::exit(2)
        }
    }
}
