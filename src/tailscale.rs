//! Tailscale integration through its CLI: list the tailnet's devices (so Macs anywhere
//! show up next to the LAN ones) and publish the web viewer with `tailscale serve`.

use serde::Serialize;
use serde_json::Value;
#[cfg(windows)]
use std::os::windows::process::CommandExt;
use std::{net::IpAddr, path::PathBuf};
use std::process::{Command, Stdio};

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

#[cfg(windows)]
fn exe() -> Option<PathBuf> {
    let pf = std::env::var_os("ProgramFiles").map(PathBuf::from).unwrap_or_else(|| "C:\\Program Files".into());
    let p = pf.join("Tailscale").join("tailscale.exe");
    p.exists().then_some(p)
}

/// The Mac App Store / standalone app ships its CLI inside the bundle; Homebrew puts it on PATH.
#[cfg(not(windows))]
fn exe() -> Option<PathBuf> {
    let app = PathBuf::from("/Applications/Tailscale.app/Contents/MacOS/Tailscale");
    if app.exists() {
        return Some(app);
    }
    ["/opt/homebrew/bin/tailscale", "/usr/local/bin/tailscale"].iter().map(PathBuf::from).find(|p| p.exists())
}

fn run(args: &[&str]) -> Option<(bool, String)> {
    let mut cmd = Command::new(exe()?);
    cmd.args(args).stdin(Stdio::null());
    // The app bundle's binary is GUI and CLI in one; launched outside a terminal (Itda opened
    // from Finder) it tries to start the GUI and never answers unless told to be the CLI.
    #[cfg(not(windows))]
    cmd.env("TAILSCALE_BE_CLI", "1");
    #[cfg(windows)]
    cmd.creation_flags(CREATE_NO_WINDOW);
    let out = cmd.output().ok()?;
    let text = format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
    Some((out.status.success(), text))
}

#[derive(Serialize, Clone, Debug, Default)]
pub struct Peer {
    pub name: String,
    /// MagicDNS name without the trailing dot ("mac-mini.tail1234.ts.net").
    pub dns: String,
    pub ip: String,
    /// "macOS" | "windows" | "linux" | "iOS" | …
    pub os: String,
    pub online: bool,
    /// An online Linux peer without an open screen port, offered for file setup.
    pub files_only: bool,
    /// A reachable SSH port, or none for a Linux peer offered for manual file setup.
    pub ssh_port: Option<u16>,
    /// The direct path to it ("ip:port"), empty when relayed.
    #[serde(skip)]
    pub cur: String,
}

#[derive(Serialize, Clone, Debug, Default)]
pub struct Status {
    pub installed: bool,
    pub running: bool,
    pub me: Peer,
    pub peers: Vec<Peer>,
    /// HTTPS certificates are enabled for the tailnet (needed by `tailscale serve`).
    pub https: bool,
    /// Tailscale's own state ("Running", "NeedsLogin", "Stopped", ...), so the app can say
    /// what to do next on this computer.
    pub state: String,
}

fn peer(v: &Value) -> Peer {
    Peer {
        name: v["HostName"].as_str().unwrap_or("").to_string(),
        dns: v["DNSName"].as_str().unwrap_or("").trim_end_matches('.').to_string(),
        ip: v["TailscaleIPs"].get(0).and_then(Value::as_str).unwrap_or("").to_string(),
        os: v["OS"].as_str().unwrap_or("").to_string(),
        online: v["Online"].as_bool().unwrap_or(false),
        files_only: false,
        ssh_port: None,
        cur: v["CurAddr"].as_str().unwrap_or("").to_string(),
    }
}

/// The local-network IPv4 of a direct path ("192.168.0.5:41641"), if it is one.
pub fn lan_ip(cur: &str) -> Option<String> {
    let ip: std::net::Ipv4Addr = cur.rsplit_once(':')?.0.parse().ok()?;
    ip.is_private().then(|| ip.to_string())
}

pub fn status(saved: Option<&[crate::store::Host]>) -> Status {
    let Some((_, out)) = run(&["status", "--json"]) else { return Status::default() };
    let Ok(v) = serde_json::from_str::<Value>(&out) else { return Status { installed: true, ..Status::default() } };
    parse_status(&v, saved)
}

fn parse_status(v: &Value, saved: Option<&[crate::store::Host]>) -> Status {
    let mut peers: Vec<Peer> = v["Peer"].as_object().map(|m| m.values().map(peer).collect()).unwrap_or_default();
    keep_openable(&mut peers, saved);
    peers.sort_by(|a, b| (!a.online, &a.name).cmp(&(!b.online, &b.name)));
    Status {
        installed: true,
        running: v["BackendState"].as_str() == Some("Running"),
        state: v["BackendState"].as_str().unwrap_or("").to_string(),
        me: peer(&v["Self"]),
        peers,
        https: v["CertDomains"].as_array().is_some_and(|a| !a.is_empty()),
    }
}

/// The ports a device of this kind is opened on: screen sharing / VNC, and for a PC also
/// Remote Desktop. (Linux VNC servers often sit on display :1.)
fn ports(os: &str) -> &'static [u16] {
    match os {
        "macOS" => &[5900],
        "windows" => &[5900, 3389],
        "linux" => &[5900, 5901],
        _ => &[],
    }
}

/// Consider one explicit saved endpoint for this peer, then the two standard candidates.
fn ssh_ports(peer: &Peer, ip: IpAddr, saved: &[crate::store::Host]) -> Vec<u16> {
    let mut candidates = vec![22, 2222];
    if let Some(port) = saved.iter().filter(|h| {
        h.is_files() && h.files.method != "smb" && !(h.files.method == "auto" && !h.files.share.is_empty())
    }).find_map(|h| {
        let (host, port) = crate::files::ssh_endpoint(h);
        (host.parse::<IpAddr>().ok() == Some(ip)
            || (!peer.dns.is_empty() && host.trim_end_matches('.').eq_ignore_ascii_case(&peer.dns)))
            .then_some(port)
            .filter(|port| ![0, 22].contains(port))
    }) {
        if !candidates.contains(&port) {
            candidates.insert(1, port);
        }
    }
    candidates
}

/// Keep screen peers, and offer online Linux peers for files even when SSH has to be
/// configured manually. Probe concurrently so an unanswered port costs at most one second.
fn keep_openable(peers: &mut Vec<Peer>, saved: Option<&[crate::store::Host]>) {
    let outcomes = std::thread::scope(|scope| {
        let probes: Vec<_> = peers.iter().map(|peer| {
            let ip = peer.ip.parse::<IpAddr>().ok()?;
            let screens = if peer.online { ports(&peer.os) } else { &[] };
            let ssh = saved.filter(|_| peer.online && peer.os == "linux")
                .map_or_else(Vec::new, |saved| ssh_ports(peer, ip, saved));
            let tasks = screens.iter().chain(&ssh).map(|&port| {
                scope.spawn(move || std::net::TcpStream::connect_timeout(&(ip, port).into(), PROBE).is_ok())
            }).collect::<Vec<_>>();
            Some((peer.online, screens.len(), ssh, tasks))
        }).collect();
        probes.into_iter().map(|probe| {
            let (online, screens, ssh, tasks) = probe?;
            if !online {
                return Some((false, None));
            }
            let answers: Vec<_> = tasks.into_iter().map(|task| task.join().unwrap_or(false)).collect();
            classify_ports(screens, &ssh, &answers)
        }).collect::<Vec<_>>()
    });
    let mut outcomes = outcomes.into_iter();
    peers.retain_mut(|peer| match outcomes.next().flatten() {
        Some((files_only, ssh_port)) => {
            peer.files_only = files_only;
            peer.ssh_port = ssh_port;
            true
        }
        None => false,
    });
}

fn classify_ports(screen_count: usize, ssh_ports: &[u16], answers: &[bool]) -> Option<(bool, Option<u16>)> {
    let (screen, ssh) = answers.split_at(screen_count);
    if screen.contains(&true) {
        return Some((false, None));
    }
    let ssh_port = ssh_ports.iter().zip(ssh).find_map(|(&port, &open)| open.then_some(port));
    (!ssh_ports.is_empty()).then_some((true, ssh_port))
}

const PROBE: std::time::Duration = std::time::Duration::from_millis(1000);

/// Is the web viewer currently published over HTTPS on this tailnet?
pub fn serving(port: u16, dns: &str) -> bool {
    !dns.is_empty() && run(&["serve", "status", "--json"])
        .is_some_and(|(ok, out)| ok && serves_web_viewer(&out, port, dns))
}

fn serves_web_viewer(status: &str, port: u16, dns: &str) -> bool {
    let Ok(config) = serde_json::from_str::<Value>(status) else { return false };
    let host = format!("{dns}:443");
    let target = format!("http://127.0.0.1:{port}");
    config["TCP"]["443"]["HTTPS"] == true
        && config["Web"].as_object()
            .and_then(|web| web.iter().find(|(name, _)| name.eq_ignore_ascii_case(&host)))
            .and_then(|(_, config)| config["Handlers"]["/"]["Proxy"].as_str())
            .is_some_and(|proxy| proxy.trim_end_matches('/') == target)
}

/// `tailscale serve`: https://<this-pc>.<tailnet>.ts.net/ → the local web viewer.
pub fn serve(port: u16, on: bool) -> Result<(), String> {
    let target = format!("http://127.0.0.1:{port}");
    let args: Vec<&str> = if on { vec!["serve", "--bg", "--yes", &target] } else { vec!["serve", "--https=443", "off"] };
    match run(&args) {
        None => Err(tr!("net.tailscaleMissing").into()),
        Some((true, _)) => Ok(()),
        Some((false, out)) => {
            crate::log!("tailscale serve: {out}");
            let line = out.lines().find(|l| !l.trim().is_empty()).unwrap_or("").trim();
            Err(if out.contains("Access denied") || out.contains("operator") {
                tr!("net.tailscaleOperator").into()
            } else if out.contains("HTTPS") || out.contains("cert") {
                tr!("net.tailscaleHttps").into()
            } else {
                line.to_string()
            })
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn status_says_what_tailscale_is_doing() {
        let st = super::parse_status(&serde_json::json!({"BackendState": "NeedsLogin", "Self": {"HostName": "studio"}}), None);
        assert!(st.installed && !st.running && st.state == "NeedsLogin" && st.peers.is_empty());
        let st = super::parse_status(&serde_json::json!({"BackendState": "Running", "Self": {"HostName": "studio"}}), None);
        assert!(st.running && st.state == "Running" && st.me.name == "studio");
    }

    #[test]
    fn ssh_probe_adds_only_a_port_saved_for_this_files_endpoint() {
        use super::*;
        let peer = Peer { dns: "nas.tail.ts.net".into(), ..Default::default() };
        let ip = "fd7a::1".parse().unwrap();
        let files = |host: &str| crate::store::Host {
            kind: "files".into(), host: host.into(), ..Default::default()
        };
        let mut unrelated = files("other.tail.ts.net:8090");
        unrelated.files.host = "other.local".into();
        let mut smb = files("nas.tail.ts.net:445");
        smb.files.method = "smb".into();
        let mut override_port = files("screen.tail.ts.net:2222");
        override_port.files.host = "NAS.TAIL.TS.NET.".into();
        override_port.files.port = 2022;
        let saved = vec![unrelated, smb, override_port, files("[fd7a::1]:2023")];
        assert_eq!(ssh_ports(&peer, ip, &saved), [22, 2022, 2222]);
        assert_eq!(ssh_ports(&peer, ip, &saved[3..]), [22, 2023, 2222]);
        assert_eq!(ssh_ports(&peer, ip, &[files("nas.tail.ts.net:2222")]), [22, 2222]);
        assert_eq!(ssh_ports(&peer, ip, &[files("other.tail.ts.net:2022")]), [22, 2222]);
    }

    #[test]
    fn a_screen_wins_and_an_unverified_linux_peer_remains_available_for_manual_setup() {
        use super::classify_ports;
        let ports = [22, 2022, 2222];
        assert_eq!(classify_ports(2, &ports, &[false, true, false, true, true]), Some((false, None)));
        assert_eq!(classify_ports(2, &ports, &[false, false, true, true, true]), Some((true, Some(22))));
        assert_eq!(classify_ports(2, &ports, &[false, false, false, true, true]), Some((true, Some(2022))));
        assert_eq!(classify_ports(2, &ports, &[false, false, false, false, true]), Some((true, Some(2222))));
        assert_eq!(classify_ports(2, &ports, &[false; 5]), Some((true, None)));
        assert_eq!(classify_ports(2, &[], &[false, false]), None);
    }

    #[test]
    fn serve_status_requires_https_and_the_exact_root_proxy() {
        let mut status = serde_json::json!({
            "TCP": {"443": {"HTTPS": true}},
            "Web": {"pc.example.ts.net:443": {"Handlers": {"/": {"Proxy": "http://127.0.0.1:8780"}}}}
        });
        let ready = |status: &serde_json::Value| super::serves_web_viewer(&status.to_string(), 8780, "pc.example.ts.net");
        assert!(ready(&status));
        assert!(super::serves_web_viewer(&status.to_string(), 8780, "PC.Example.TS.net"));
        assert!(!super::serves_web_viewer(&status.to_string(), 878, "pc.example.ts.net"));
        assert!(!super::serves_web_viewer(&status.to_string(), 8780, "other.example.ts.net"));
        status["TCP"]["443"] = serde_json::json!({"TCPForward": "127.0.0.1:8780"});
        assert!(!ready(&status));
        status["TCP"]["443"] = serde_json::json!({"HTTP": true});
        assert!(!ready(&status));
        status["TCP"]["443"] = serde_json::json!({"HTTPS": true});
        status["Web"]["pc.example.ts.net:443"]["Handlers"] =
            serde_json::json!({"/other": {"Proxy": "http://127.0.0.1:8780"}});
        assert!(!ready(&status));
    }

    #[test]
    fn only_a_private_direct_path_is_a_lan_address() {
        assert_eq!(super::lan_ip("192.168.32.32:41641").as_deref(), Some("192.168.32.32"));
        assert_eq!(super::lan_ip("10.0.0.7:41641").as_deref(), Some("10.0.0.7"));
        assert_eq!(super::lan_ip("211.234.10.1:41641"), None);
        assert_eq!(super::lan_ip(""), None);
        assert_eq!(super::lan_ip("[fd00::1]:41641"), None);
    }
}
