//! Tailscale integration through its CLI: list the tailnet's devices (so Macs anywhere
//! show up next to the LAN ones) and publish the web viewer with `tailscale serve`.

use serde::Serialize;
use serde_json::Value;
#[cfg(windows)]
use std::os::windows::process::CommandExt;
use std::path::PathBuf;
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
    /// A Linux device answering only SSH: no screen to open, only its files.
    pub files_only: bool,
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
        cur: v["CurAddr"].as_str().unwrap_or("").to_string(),
    }
}

/// The local-network IPv4 of a direct path ("192.168.0.5:41641"), if it is one.
pub fn lan_ip(cur: &str) -> Option<String> {
    let ip: std::net::Ipv4Addr = cur.rsplit_once(':')?.0.parse().ok()?;
    ip.is_private().then(|| ip.to_string())
}

pub fn status() -> Status {
    let Some((_, out)) = run(&["status", "--json"]) else { return Status::default() };
    let Ok(v) = serde_json::from_str::<Value>(&out) else { return Status { installed: true, ..Status::default() } };
    parse_status(&v)
}

fn parse_status(v: &Value) -> Status {
    let mut peers: Vec<Peer> = v["Peer"].as_object().map(|m| m.values().map(peer).collect()).unwrap_or_default();
    keep_openable(&mut peers);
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

/// Drop online devices with nothing to open: none of their ports answers. Offline ones
/// stay (they can't be asked; they'll answer once they're back). A Linux device answering
/// only SSH stays as a files-only one (a headless server). All asked at once.
fn keep_openable(peers: &mut Vec<Peer>) {
    // (keep, files only)
    let open: Vec<(bool, bool)> = std::thread::scope(|sc| {
        let asks: Vec<_> = peers
            .iter()
            .map(|p| {
                sc.spawn(move || {
                    let Ok(ip) = p.ip.parse::<std::net::IpAddr>() else { return (false, false) };
                    let answers = |port: u16| std::net::TcpStream::connect_timeout(&(ip, port).into(), PROBE).is_ok();
                    if !p.online || ports(&p.os).iter().any(|&port| answers(port)) {
                        return (true, false);
                    }
                    let ssh = p.os == "linux" && answers(22);
                    (ssh, ssh)
                })
            })
            .collect();
        asks.into_iter().map(|a| a.join().unwrap_or((false, false))).collect()
    });
    let mut i = 0;
    peers.retain_mut(|p| {
        i += 1;
        p.files_only = open[i - 1].1;
        open[i - 1].0
    });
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
        let st = super::parse_status(&serde_json::json!({"BackendState": "NeedsLogin", "Self": {"HostName": "studio"}}));
        assert!(st.installed && !st.running && st.state == "NeedsLogin" && st.peers.is_empty());
        let st = super::parse_status(&serde_json::json!({"BackendState": "Running", "Self": {"HostName": "studio"}}));
        assert!(st.running && st.state == "Running" && st.me.name == "studio");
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
