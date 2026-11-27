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
  cygnusd version
  cygnusd agg-setup --name N --port P --address A/30 --client-key K --psk S [--mtu M] [--metrics-port P] [--routes a/b,c/d]
                                        aggregator: create/update an instance (command shown by the router UI)
  cygnusd netd -c <netd.json>           router network helper (WAN health, fallback LB)
  cygnusd router <cmd>                  router configuration (used by the Cockpit page):
      show | status | interfaces | validate [file|-] | apply [file|-] [--confirm SECS]
      confirm | rollback | render <file> <rootdir> | genkey <tunnel> [--force]
      agg-snippet <tunnel> | set-smtp-password (stdin) | test-alert
      service <start|stop|restart> <tunnel> | backup <file.tar.gz> | restore <file.tar.gz>";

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

fn read_cfg_arg(a: Option<&String>) -> Result<cygnusd::router::RouterConfig> {
    let s = match a.map(|s| s.as_str()) {
        None | Some("-") => {
            let mut s = String::new();
            std::io::stdin().read_to_string(&mut s)?;
            s
        }
        Some(p) => std::fs::read_to_string(p)?,
    };
    Ok(serde_json::from_str(&s)?)
}

fn ok(v: serde_json::Value) -> Result<()> {
    println!("{v}");
    Ok(())
}

fn router_cmd(a: &[String]) -> Result<()> {
    use cygnusd::router as r;
    use serde_json::json;
    match a.first().map(|s| s.as_str()) {
        Some("show") => {
            let c = if std::path::Path::new(r::CONFIG).exists() {
                r::RouterConfig::load(std::path::Path::new(r::CONFIG))?
            } else {
                r::default_config()
            };
            ok(serde_json::to_value(c)?)
        }
        Some("status") => ok(r::status()),
        Some("interfaces") => ok(json!(r::list_interfaces())),
        Some("validate") => {
            let c = read_cfg_arg(a.get(1))?;
            c.validate()?;
            ok(json!({"ok": true}))
        }
        Some("render") => {
            let c = read_cfg_arg(a.get(1))?;
            let root = a
                .get(2)
                .ok_or_else(|| anyhow::anyhow!("render <file> <rootdir>"))?;
            let files = r::render(&c)?;
            let ch = r::install(std::path::Path::new(root), &files)?;
            ok(json!({"ok": true, "files": files.len(), "changed": ch}))
        }
        Some("apply") => {
            let file = a.get(1).filter(|s| !s.starts_with("--"));
            let secs = a
                .iter()
                .position(|x| x == "--confirm")
                .and_then(|i| a.get(i + 1))
                .and_then(|s| s.parse().ok())
                .unwrap_or(120);
            let c = read_cfg_arg(file)?;
            let log = r::apply(&c, secs)?;
            ok(json!({"ok": true, "log": log, "confirm_within_s": secs}))
        }
        Some("confirm") => {
            r::confirm()?;
            ok(json!({"ok": true}))
        }
        Some("rollback") => {
            let mut log = Vec::new();
            r::rollback(&mut log)?;
            ok(json!({"ok": true, "log": log}))
        }
        Some("genkey") => {
            let t = a.get(1).ok_or_else(|| anyhow::anyhow!("genkey <tunnel>"))?;
            let pubk = r::genkey(t, a.iter().any(|x| x == "--force"))?;
            ok(json!({"ok": true, "public_key": pubk}))
        }
        Some("agg-snippet") => {
            let t = a
                .get(1)
                .ok_or_else(|| anyhow::anyhow!("agg-snippet <tunnel>"))?;
            let c = r::RouterConfig::load(std::path::Path::new(r::CONFIG))?;
            ok(json!({"ok": true, "snippet": r::agg_snippet(&c, t)?}))
        }
        Some("set-smtp-password") => {
            use std::os::unix::fs::PermissionsExt;
            let mut s = String::new();
            std::io::stdin().read_to_string(&mut s)?;
            let s = s.trim_end_matches(['\n', '\r']);
            std::fs::create_dir_all(r::KEY_DIR)?;
            let p = std::path::Path::new(r::KEY_DIR).join("smtp-password");
            std::fs::write(&p, s)?;
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o600))?;
            ok(json!({"ok": true}))
        }
        Some("test-alert") => {
            let o = std::process::Command::new("/usr/lib/cygnus/alert")
                .env("CYGNUS_ALERT_STRICT", "1")
                .arg("test alert from the Cygnus page")
                .output()?;
            ok(json!({"ok": o.status.success(), "output": String::from_utf8_lossy(&o.stderr)}))
        }
        Some("service") => {
            let (Some(act), Some(t)) = (a.get(1), a.get(2)) else {
                bail!("service <start|stop|restart> <tunnel>")
            };
            if !["start", "stop", "restart"].contains(&act.as_str())
                || !t
                    .chars()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
            {
                bail!("bad service request");
            }
            let unit = format!("cygnusd@{t}.service");
            if act != "stop" {
                // a deliberate (re)start from the UI clears a crash-loop stop
                let _ = std::process::Command::new("systemctl")
                    .args(["reset-failed", &unit])
                    .status();
            }
            let st = std::process::Command::new("systemctl")
                .args([act.as_str(), &unit])
                .status()?;
            ok(json!({"ok": st.success()}))
        }
        Some("backup") => {
            let out = a.get(1).ok_or_else(|| anyhow::anyhow!("backup <file>"))?;
            let st = std::process::Command::new("tar")
                .args([
                    "-czf",
                    out,
                    "-C",
                    "/",
                    "etc/cygnus/router.json",
                    "etc/cygnus/keys",
                ])
                .status()?;
            if !st.success() {
                bail!("tar failed");
            }
            ok(json!({"ok": true, "file": out}))
        }
        Some("restore") => {
            let f = a.get(1).ok_or_else(|| anyhow::anyhow!("restore <file>"))?;
            // only ever extract our own two paths, never anything else
            let tmp = std::env::temp_dir().join(format!("cygnus-restore-{}", std::process::id()));
            std::fs::create_dir_all(&tmp)?;
            let st = std::process::Command::new("tar")
                .args(["-xzf", f, "-C"])
                .arg(&tmp)
                .args([
                    "--no-same-owner",
                    "etc/cygnus/router.json",
                    "etc/cygnus/keys",
                ])
                .status()?;
            if !st.success() {
                bail!("not a Cygnus backup");
            }
            let c: r::RouterConfig = serde_json::from_str(&std::fs::read_to_string(
                tmp.join("etc/cygnus/router.json"),
            )?)?;
            c.validate()?;
            let kd = tmp.join("etc/cygnus/keys");
            if let Ok(rd) = std::fs::read_dir(&kd) {
                std::fs::create_dir_all(r::KEY_DIR)?;
                for e in rd.flatten() {
                    let n = e.file_name();
                    let ns = n.to_string_lossy();
                    if e.file_type()?.is_file() && !ns.contains('/') && !ns.starts_with('.') {
                        std::fs::copy(e.path(), std::path::Path::new(r::KEY_DIR).join(&n))?;
                    }
                }
            }
            let _ = std::fs::remove_dir_all(&tmp);
            let log = r::apply(&c, 120)?;
            ok(json!({"ok": true, "log": log}))
        }
        _ => bail!("{USAGE}"),
    }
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
        Some("netd") => {
            let p = conf_arg(&args)?;
            cygnusd::netd::run(&p.to_string_lossy())
        }
        Some("router") => router_cmd(&args[2..]),
        Some("agg-setup") => {
            let k = cygnusd::router::agg_setup(&args[2..])?;
            println!(
                "aggregator instance ready. Server public key (paste into the router's tunnel settings):\n{k}"
            );
            Ok(())
        }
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
