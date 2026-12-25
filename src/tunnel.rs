//! Encrypted transport: an SSH local forward through the system OpenSSH client
//! (C:\Windows\System32\OpenSSH\ssh.exe, built into Windows 10 1809+ / 11; /usr/bin/ssh on
//! macOS). Using the OS client keeps crypto out of this binary and honours the user's own
//! keys, agent and ~/.ssh/config. The password is answered through SSH_ASKPASS by
//! this same executable (`itda --askpass`), so nothing is typed into a console.

use std::io::{self, BufRead, BufReader};
use std::net::TcpListener;
#[cfg(windows)]
use std::os::windows::io::AsRawHandle;
#[cfg(windows)]
use std::os::windows::process::CommandExt;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
#[cfg(windows)]
use windows_sys::Win32::System::JobObjects::*;

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;
const ENV_SECRET: &str = "ITDA_ASKPASS_SECRET";
const ENV_KEYPASS: &str = "ITDA_ASKPASS_KEYPASS";
const ENV_HOST_KEY: &str = "ITDA_ASKPASS_HOST_KEY";
/// Whose password ENV_SECRET is: the ssh arguments naming the device, as JSON.
const ENV_TARGET: &str = "ITDA_ASKPASS_TARGET";

#[derive(Clone, Debug, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
pub struct HostKey {
    pub host: String,
    pub fingerprint: String,
}

#[derive(Clone)]
pub struct SshCfg {
    /// Host to SSH into (the Mac), without port.
    pub host: String,
    pub port: u16,
    /// Empty = let ssh decide (config file / current user).
    pub user: String,
    pub pass: String,
    /// Screen Sharing port on the Mac, reached from the Mac itself.
    pub vnc_port: u16,
    /// Private key file (empty = ssh's defaults / agent) and its passphrase.
    pub key: String,
    pub key_pass: String,
    /// Reaching a known device at another address (its LAN one): the name whose trusted host
    /// key it must present. Unknown or different keys fail before any login is sent.
    pub key_alias: String,
}

impl SshCfg {
    pub fn screen(address: &str, ssh: &crate::store::Ssh, login: &crate::store::Login, pass: String, key_alias: String) -> Self {
        let (host, vnc_port) = split_host(address, 5900);
        Self {
            host,
            port: if ssh.port == 0 { 22 } else { ssh.port },
            user: if ssh.user.is_empty() { login.user.clone() } else { ssh.user.clone() },
            pass,
            vnc_port,
            key: login.ssh_key.clone(),
            key_pass: login.key_pass.clone().unwrap_or_default(),
            key_alias,
        }
    }
}

pub struct Tunnel {
    cfg: SshCfg,
    child: Mutex<Option<Child>>,
    port: Mutex<u16>,
    /// ssh's diagnostic output (it logs to stderr), for error classification.
    log: Arc<Mutex<String>>,
    #[cfg(windows)]
    job: isize,
}

#[cfg(windows)]
pub fn ssh_exe() -> Option<PathBuf> {
    let sys = std::env::var_os("SystemRoot").map(PathBuf::from).unwrap_or_else(|| "C:\\Windows".into());
    let p = sys.join("System32").join("OpenSSH").join("ssh.exe");
    if p.exists() {
        return Some(p);
    }
    std::env::split_paths(&std::env::var_os("PATH")?).map(|d| d.join("ssh.exe")).find(|p| p.exists())
}

#[cfg(not(windows))]
pub fn ssh_exe() -> Option<PathBuf> {
    let p = PathBuf::from("/usr/bin/ssh");
    if p.exists() {
        return Some(p);
    }
    std::env::split_paths(&std::env::var_os("PATH")?).map(|d| d.join("ssh")).find(|p| p.exists())
}

/// Run ssh tools without a console window (Windows); nothing to do elsewhere.
fn quiet(cmd: &mut Command) -> &mut Command {
    #[cfg(windows)]
    cmd.creation_flags(CREATE_NO_WINDOW);
    cmd
}

/// Common SSH authentication for screen tunnels, SFTP and rsync. File workers use their
/// own connection so a bulk transfer cannot block screen/input bytes on one SSH stream.
/// The destination argument: the host alone. The account goes separately as `-l` (see
/// ssh_command), so names with '@' (Microsoft accounts, UPNs: me@outlook.com) work.
pub fn ssh_target(c: &SshCfg) -> io::Result<String> {
    if c.key_alias.starts_with('-') || c.key_alias.chars().any(|v| v.is_control() || v.is_whitespace()) {
        return Err(err(io::ErrorKind::InvalidInput, tr!("ssh.checkAddress")));
    }
    if c.host.is_empty() || c.host.starts_with('-') || c.host.chars().any(|v| v.is_control() || v.is_whitespace() || v == '@') || c.user.starts_with('-') || c.user.chars().any(|v| v.is_control()) {
        return Err(err(io::ErrorKind::InvalidInput, tr!("ssh.checkAddressUser")));
    }
    Ok(c.host.clone())
}

pub fn ssh_command(c: &SshCfg) -> io::Result<Command> {
    ssh_command_strict(c)
}
pub fn ssh_command_strict(c:&SshCfg)->io::Result<Command> {ssh_command_with_check(c, "yes")}
fn ssh_command_with_check(c: &SshCfg, check: &str) -> io::Result<Command> {
    ssh_target(c)?;
    let exe = ssh_exe().ok_or_else(|| crate::rfb::kinded(io::ErrorKind::NotFound, "ssh_missing", tr!("ssh.missing")))?;
    let mut cmd = Command::new(exe);
    // At another address of a known device: only its already trusted key will do.
    let check = if c.key_alias.is_empty() { check } else { "yes" };
    if !c.key_alias.is_empty() {
        cmd.arg("-o").arg(format!("HostKeyAlias={}", host_key_name(&c.key_alias, c.port)));
    }
    cmd.arg("-T").arg("-o").arg(format!("StrictHostKeyChecking={check}")).arg("-o")
        .arg(known_hosts_option(&known_hosts_files()))
        .args(["-o", "VerifyHostKeyDNS=no", "-o", "NoHostAuthenticationForLocalhost=no", "-o", "ServerAliveInterval=10", "-o", "ServerAliveCountMax=3", "-o", "ConnectTimeout=10", "-o", "NumberOfPasswordPrompts=1", "-o", "BatchMode=no"])
        .arg("-p").arg(c.port.to_string())
        .args(if c.user.is_empty() { None } else { Some(["-l", c.user.as_str()]) }.into_iter().flatten())
        .env("LC_ALL", "C")
        .env("SSH_ASKPASS", std::env::current_exe()?).env("SSH_ASKPASS_REQUIRE", "force")
        .env(ENV_SECRET, &c.pass).env(ENV_KEYPASS, &c.key_pass).env(ENV_TARGET, target_args(c)).env_remove(ENV_HOST_KEY);
    if !c.key.is_empty() { cmd.arg("-i").arg(&c.key).args(["-o", "IdentitiesOnly=yes"]); }
    quiet(&mut cmd);
    Ok(cmd)
}

fn unknown_host_name(line: &str) -> Option<&str> {
    let (_, host) = line.strip_prefix("No ")?
        .strip_suffix(" and you have requested strict checking.")?
        .split_once(" host key is known for ")?;
    (!host.is_empty()).then_some(host)
}

/// Show the exact OpenSSH trust name alongside the configured destination and login.
pub fn host_key_prompt(key: &HostKey, address: &str, cfg: &SshCfg) -> serde_json::Value {
    serde_json::json!({"host":key.host,"fingerprint":key.fingerprint,"address":address,"user":cfg.user})
}

/// Only a strict unknown-key failure is eligible for approval. OpenSSH reports the
/// negotiated key and the exact name it would use in known_hosts, including aliases/ports.
fn unknown_host_key(log: &str) -> Option<HostKey> {
    if log.contains("REMOTE HOST IDENTIFICATION HAS CHANGED") || log.contains("REVOKED HOST KEY") {
        return None;
    }
    let mut key = None;
    for line in log.lines() {
        if let Some(server_key) = line.strip_prefix("debug1: Server host key: ")
            .or_else(|| line.strip_prefix("debug1: Server host certificate: "))
        {
            key = server_key.split_whitespace().nth(1)
                .map(|fp| fp.trim_end_matches(',')).filter(|fp| valid_fingerprint(fp));
        }
        if let Some(host) = unknown_host_name(line) {
            return Some(HostKey { host: host.to_string(), fingerprint: key?.to_string() });
        }
    }
    None
}

fn valid_fingerprint(fingerprint: &str) -> bool {
    fingerprint.strip_prefix("SHA256:").is_some_and(|digest| {
        digest.len() == 43 && digest.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'+' || b == b'/')
    })
}

fn accepts_host_key(prompt: &str, key: &HostKey) -> bool {
    let mut lines = prompt.lines();
    let matches_host = lines.next()
        .and_then(|line| line.strip_prefix("The authenticity of host '"))
        .and_then(|line| line.trim_end_matches('.').strip_suffix("' can't be established"))
        .is_some_and(|host| host == key.host || host.strip_prefix(&key.host).is_some_and(|ip| {
            ip.starts_with(" (") && ip.ends_with(')')
        }));
    matches_host && valid_fingerprint(&key.fingerprint)
        && lines.find_map(|line| line.split_once(" key fingerprint is"))
            .is_some_and(|(_, fp)| fp.trim_start_matches(':').trim().trim_end_matches('.') == key.fingerprint)
}

#[derive(Debug)]
pub enum HostKeyError {
    Unconfirmed(HostKey),
    Changed { name: Option<String>, error: io::Error },
    Failed(io::Error),
}

/// Check host identity without sending credentials. Only an explicit approval enables
/// OpenSSH's ask mode. Our askpass then answers for the exact host and key displayed,
/// leaving OpenSSH to write its normal known_hosts record (including HashKnownHosts).
pub fn verify_host_key(cfg: &SshCfg, approval: Option<&HostKey>, check: impl Fn() -> io::Result<()>) -> Result<(), HostKeyError> {
    use HostKeyError::*;
    static APPROVAL: Mutex<()> = Mutex::new(());
    // Two simultaneous confirmations in one app must recheck known_hosts in order.
    let _approval_lock = approval.map(|_| APPROVAL.lock().unwrap());
    check().map_err(Failed)?;
    let mut probe = cfg.clone();
    probe.pass.clear();
    probe.key.clear();
    probe.key_pass.clear();
    let mut cmd = ssh_command_with_check(&probe, if approval.is_some() { "ask" } else { "yes" }).map_err(Failed)?;
    if let Some(key) = approval {
        cmd.env(ENV_HOST_KEY, serde_json::to_string(key).map_err(io::Error::other).map_err(Failed)?);
        // The older OpenSSH shipped with Windows uses DISPLAY to enable its askpass fallback.
        #[cfg(windows)]
        cmd.env("DISPLAY", "itda");
    }
    cmd.args(["-v", "-o", "ControlMaster=no", "-o", "ControlPath=none", "-o", "PreferredAuthentications=none",
        "-o", "PubkeyAuthentication=no", "-o", "GSSAPIAuthentication=no", "-o", "HostbasedAuthentication=no",
        "-o", "PasswordAuthentication=no", "-o", "KbdInteractiveAuthentication=no", "-o", "FingerprintHash=sha256",
        "-o", "UpdateHostKeys=no", "-o", "ClearAllForwardings=yes", "-o", "PermitLocalCommand=no", "-s"])
        .arg(ssh_target(&probe).map_err(Failed)?).arg("itda-host-key-probe")
        .env("LC_ALL", "C").stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::piped());
    let mut child = cmd.spawn().map_err(Failed)?;
    register_child(&child);
    let pipe = child.stderr.take().unwrap();
    let (send, recv) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        use std::io::Read;
        let mut log = Vec::new();
        let _ = BufReader::new(pipe).take(256 * 1024).read_to_end(&mut log);
        let _ = send.send(String::from_utf8_lossy(&log).into_owned());
    });
    let deadline = Instant::now() + Duration::from_secs(15);
    let log = loop {
        if let Err(e) = check() {
            kill_and_reap(child);
            return Err(Failed(e));
        }
        if Instant::now() >= deadline {
            kill_and_reap(child);
            return Err(Failed(err(io::ErrorKind::TimedOut, tr!("ssh.timeout"))));
        }
        match recv.recv_timeout(Duration::from_millis(50)) {
            Ok(log) => {
                reap_detached(child);
                break log;
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                kill_and_reap(child);
                return Err(Failed(err(io::ErrorKind::UnexpectedEof, tr!("ssh.hostKeyCheckFailed"))));
            }
        }
    };
    if log.contains("REVOKED HOST KEY") {
        return Err(Changed { name: None, error: classify(&log) });
    }
    if log.contains("REMOTE HOST IDENTIFICATION HAS CHANGED") {
        let name = cfg.key_alias.is_empty().then(|| log.lines().find_map(|line| {
            line.strip_prefix("Host key for ").or_else(|| line.split_once(" host key for ").map(|(_, name)| name))?
                .strip_suffix(" has changed and you have requested strict checking.")
        })).flatten().map(str::to_string);
        return Err(Changed { name, error: classify(&log) });
    }
    if approval.is_none() && cfg.key_alias.is_empty() {
        if let Some(key) = unknown_host_key(&log) {
            return Err(Unconfirmed(key));
        }
    }
    // The server refused the unauthenticated probe, or explicitly allows the `none` method.
    // In either case OpenSSH only reaches this stage once it has verified the host key.
    if log.lines().any(|line| line.starts_with("debug1: Authentications that can continue:")
        || line.starts_with("Authenticated to ") || line.starts_with("debug1: Authentication succeeded (none)"))
    {
        if log.contains("Failed to add the host to the list of known hosts") {
            return Err(Failed(err(io::ErrorKind::PermissionDenied, tr!("ssh.hostKeyWriteFailed"))));
        }
        return Ok(());
    }
    if approval.is_some() && log.contains("Host key verification failed") {
        return Err(Failed(crate::rfb::kinded(io::ErrorKind::PermissionDenied, "ssh_unconfirmed", tr!("ssh.hostKeyCheckFailed"))));
    }
    Err(Failed(classify(&log)))
}

pub fn known_hosts() -> PathBuf {
    crate::store::dir().join("known_hosts")
}

/// The file earlier Itda wrote to by mistake: it passed the path unquoted, and ssh took the
/// first word ("~/Library/Application"). Still read, so host keys, revocations and CAs trusted
/// back then keep their effect. Itda never moves or deletes it; new keys go to the first file,
/// while an explicit "forget changed key" and ssh's own UpdateHostKeys may edit entries in it.
fn legacy_known_hosts() -> Option<PathBuf> {
    let full = known_hosts().to_string_lossy().into_owned();
    let first = full.split_whitespace().next()?;
    (first != full).then(|| PathBuf::from(first)).filter(|p| p.is_file())
}

/// Trust files ssh reads, in order; it writes new host keys to the first one only.
pub fn known_hosts_files() -> Vec<PathBuf> {
    std::iter::once(known_hosts()).chain(legacy_known_hosts()).collect()
}

/// ssh reads this option's value as a whitespace-separated list of files, and macOS's data
/// folder is in "Application Support": each path is quoted.
fn known_hosts_option(files: &[PathBuf]) -> String {
    let quoted: Vec<String> = files.iter().map(|f| format!("\"{}\"", f.to_string_lossy().replace('\\', "\\\\").replace('"', "\\\""))).collect();
    format!("UserKnownHostsFile={}", quoted.join(" "))
}

/// How known_hosts names `host` reached on `port` (ssh takes a HostKeyAlias as is, without
/// adding the port itself).
pub fn host_key_name(host: &str, port: u16) -> String {
    if port == 22 { host.to_string() } else { format!("[{host}]:{port}") }
}

/// `host[:port]` → (host, port), keeping bracketed IPv6 intact.
pub fn split_host(s: &str, default: u16) -> (String, u16) {
    if let Some(rest) = s.strip_prefix('[') {
        if let Some((h, p)) = rest.split_once(']') {
            return (h.to_string(), p.strip_prefix(':').and_then(|p| p.parse().ok()).unwrap_or(default));
        }
    }
    match s.rsplit_once(':') {
        Some((h, p)) if !h.contains(':') => (h.to_string(), p.parse().unwrap_or(default)),
        _ => (s.to_string(), default),
    }
}

/// Use fixed labels for milestones and forwarding errors. Server text and paths stay off
/// the log, including the suffix that a remote server can send for a channel rejection.
fn tunnel_event(line: &str) -> Option<String> {
    if let Some(debug) = line.strip_prefix("debug1: ") {
        return ["Connecting to ", "Connection established", "Local forwarding listening on"]
            .into_iter()
            .zip(["connecting", "connection established", "local forwarding ready"])
            .find_map(|(prefix, event)| debug.starts_with(prefix).then(|| event.to_string()));
    }
    let (channel, reason) = line.strip_prefix("channel ")?.split_once(": open failed: connect failed")?;
    let channel = channel.parse::<u32>().ok()?;
    let cause = match reason {
        "" => "unspecified",
        ": Connection refused" => "refused",
        ": Connection timed out" | ": Operation timed out" => "timeout",
        ": No route to host" | ": Network is unreachable" => "unreachable",
        _ if reason.starts_with(": ") => "other",
        _ => return None,
    };
    Some(format!("channel {channel}: open failed: connect failed ({cause})"))
}

fn refused_auth_methods(log: &str) -> Option<&str> {
    log.lines().map(str::trim).rev().find(|line| !line.starts_with("debug") && !line.is_empty())?
        .split_once(": Permission denied (")?.1.strip_suffix(").")
}

fn failure_summary(kind: &str, log: &str) -> String {
    let methods = refused_auth_methods(log).or_else(|| log.lines().rev().find_map(|line| {
        line.trim().strip_prefix("debug1: Authentications that can continue: ")
    })).unwrap_or_default();
    let allowed = ["publickey", "password", "keyboard-interactive", "hostbased", "gssapi-with-mic", "gssapi-keyex", "none"];
    let methods = allowed.into_iter().filter(|name| methods.split(',').any(|text| text.trim() == *name))
        .collect::<Vec<_>>().join(",");
    let methods = if methods.is_empty() { "unknown" } else { &methods };
    format!("failure kind={kind} auth_methods={methods}")
}

fn err(kind: io::ErrorKind, msg: &str) -> io::Error {
    io::Error::new(kind, msg.to_string())
}

/// Prefer explicit client diagnostics. The terminal method list alone doesn't prove
/// which methods were tried or why a mixed-method login failed.
fn auth_hint(log: &str) -> Option<(&'static str, &'static str)> {
    let lines = || log.lines().map(str::trim);
    let has = |phrase: &str| lines().any(|line| line.contains(phrase));
    let refused_methods = refused_auth_methods(log);
    if lines().any(|line| line.starts_with("Received disconnect from ")
        && line.ends_with(": Too many authentication failures")) {
        Some(("ssh_auth_too_many", "ssh.authTooMany"))
    } else if refused_methods.is_some() && lines().any(|line|
        line == "Your account has expired; please contact your system administrator."
        || (line.starts_with("Account ") && line.ends_with(" not allowed to log in."))
    ) {
        Some(("ssh_auth_account", "ssh.authAccount"))
    } else if refused_methods.is_some() && lines().any(|line| line.starts_with("Load key ") && (
        line.ends_with(": incorrect passphrase supplied to decrypt private key")
        || line.ends_with(": passphrase is too short (minimum five characters)")
    )) {
        Some(("ssh_auth_passphrase", "ssh.authPassphrase"))
    } else if refused_methods.is_some() && lines().any(|line|
        line == "Could not open a connection to your authentication agent."
        || ((line.starts_with("sign_and_send_pubkey:") || line.starts_with("get_agent_identities:"))
            && line.ends_with("agent refused operation"))
    ) {
        Some(("ssh_auth_agent", "ssh.authAgent"))
    } else if refused_methods.is_some() && (lines().any(|line| line == "Permission denied, please try again.")
        || lines().skip_while(|line| *line != "debug1: Next authentication method: password").skip(1)
            .take_while(|line| !line.starts_with("debug1: Next authentication method: "))
            .any(|line| line.starts_with("debug1: Authentications that can continue:")))
    {
        Some(("ssh_auth_password", "ssh.authPassword"))
    } else if refused_methods == Some("publickey") {
        if has("debug1: Offering public key:") && !has("debug1: Server accepts key:") {
            Some(("ssh_auth_key_rejected", "ssh.authKeyRejected"))
        } else {
            Some(("ssh_auth_publickey", "ssh.authPublicKey"))
        }
    } else {
        None
    }
}

pub(crate) fn is_auth_failure(kind: &str) -> bool {
    kind == "ssh_auth" || kind.starts_with("ssh_auth_")
}

/// Turn ssh's log into the error a person should see.
pub(crate) fn classify(log: &str) -> io::Error {
    use crate::rfb::kinded;
    use io::ErrorKind::*;
    let has = |s: &str| log.contains(s);
    if has("REVOKED HOST KEY") {
        kinded(PermissionDenied, "ssh_hostkey", tr!("ssh.hostKeyRevoked"))
    } else if has("REMOTE HOST IDENTIFICATION HAS CHANGED") {
        kinded(PermissionDenied, "ssh_hostkey", tr!("ssh.hostKeyChanged"))
    } else if log.lines().any(|line| unknown_host_name(line).is_some()) {
        kinded(PermissionDenied, "ssh_unknown_key", tr!("ssh.unknownHostKey"))
    } else if has("Host key verification failed") {
        kinded(PermissionDenied, "ssh_unconfirmed", tr!("ssh.hostKeyCheckFailed"))
    } else if let Some((kind, hint)) = auth_hint(log) {
        kinded(PermissionDenied, kind, crate::i18n::text(hint))
    } else if has("Permission denied") || has("Too many authentication failures") {
        kinded(PermissionDenied, "ssh_auth", tr!("ssh.authFailed"))
    } else if has("Could not resolve hostname") {
        kinded(NotFound, "dns", tr!("conn.hostNotFound"))
    } else if has("Connection refused") {
        kinded(ConnectionRefused, "ssh_refused", tr!("ssh.refused"))
    } else if has("timed out") {
        err(TimedOut, tr!("ssh.timeout"))
    } else if has("No route to host") || has("Network is unreachable") {
        kinded(Other, "unreachable", tr!("ssh.unreachable"))
    } else {
        let last = log.lines().rev().find(|l| !l.starts_with("debug")).unwrap_or("").trim();
        err(Other, &tr!("ssh.failed", error = last))
    }
}

#[cfg(windows)]
fn job() -> isize {
    // Every ssh we start dies with us, even if this process crashes.
    unsafe {
        let j = CreateJobObjectW(std::ptr::null(), std::ptr::null());
        let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
        info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        SetInformationJobObject(j, JobObjectExtendedLimitInformation, &info as *const _ as _, size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32);
        j as isize
    }
}

/// Keep file transport subprocesses in a kill-on-close job on Windows, including their
/// descendants. macOS transports exit when their pipes close and are reaped on disconnect.
pub fn register_child(child: &Child) {
    #[cfg(windows)] unsafe {
        static FILE_JOB: std::sync::OnceLock<isize> = std::sync::OnceLock::new();
        let handle = FILE_JOB.get_or_init(job);
        AssignProcessToJobObject(*handle as _, child.as_raw_handle() as _);
    }
    #[cfg(not(windows))] let _ = child;
}

/// Kill a child and reap it, so it doesn't stay behind as a zombie (`<defunct>`) until Itda
/// exits. After a kill the wait is normally immediate; if not, it finishes on its own thread
/// rather than holding up the caller (a Drop, a timeout path).
pub fn kill_and_reap(mut child: Child) {
    let _ = child.kill();
    if !matches!(child.try_wait(), Ok(Some(_))) {
        reap_detached(child);
    }
}

/// Wait for a child nobody else waits for (fire-and-forget helpers), on its own thread.
pub fn reap_detached(mut child: Child) {
    let spawned = std::thread::Builder::new().name("reap".into()).spawn(move || {
        let _ = child.wait();
    });
    if let Err(e) = spawned {
        crate::log!("child process not reaped: {e}");
    }
}

impl Tunnel {
    pub fn open(cfg: SshCfg) -> io::Result<Arc<Tunnel>> {
        let t = Arc::new(Tunnel {
            cfg,
            child: Mutex::new(None),
            port: Mutex::new(0),
            log: Arc::new(Mutex::new(String::new())),
            #[cfg(windows)]
            job: job(),
        });
        t.start()?;
        Ok(t)
    }

    fn start(&self) -> io::Result<()> {
        let lport = TcpListener::bind(("127.0.0.1", 0))?.local_addr()?.port();
        let c = &self.cfg;
        let target = ssh_target(c)?;
        let mut cmd = ssh_command(c)?;
        // A screen tunnel carries input and frames: mark it low-delay. Without a session ssh
        // treats it as bulk, and older OpenSSH (Windows' own) sends bulk as background
        // traffic (DSCP CS1), the lowest Wi-Fi queue. (File transfers stay bulk.)
        // Its own connection: through a ControlMaster from the user's ssh config, the forward
        // would be requested of the master and this ssh would exit at once.
        cmd.args(["-o", "ControlMaster=no", "-o", "ControlPath=none"]);
        cmd.args(["-v", "-N", "-o", "IPQoS=lowdelay", "-o", "ExitOnForwardFailure=yes", "-L"])
            .arg(format!("127.0.0.1:{lport}:localhost:{}", c.vnc_port))
            .arg(&target)
            .stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::piped());
        crate::log!("ssh tunnel -> {target}:{} forwarding 127.0.0.1:{lport} -> localhost:{}", c.port, c.vnc_port);
        let mut child = cmd.spawn()?;
        #[cfg(windows)]
        unsafe {
            AssignProcessToJobObject(self.job as _, child.as_raw_handle() as _)
        };
        self.log.lock().unwrap().clear();
        let (log, err_pipe) = (self.log.clone(), child.stderr.take().unwrap());
        std::thread::spawn(move || {
            for line in BufReader::new(err_pipe).lines().map_while(Result::ok) {
                if let Some(event) = tunnel_event(&line) {
                    crate::log!("ssh: {event}");
                }
                let mut l = log.lock().unwrap();
                l.push_str(&line);
                l.push('\n');
            }
        });
        let end = Instant::now() + Duration::from_secs(30);
        loop {
            if self.log.lock().unwrap().contains("Local forwarding listening on") {
                break;
            }
            if child.try_wait()?.is_some() {
                std::thread::sleep(Duration::from_millis(100)); // let the reader drain
                let log = self.log.lock().unwrap();
                let e = classify(&log);
                crate::log!("ssh: {}", failure_summary(crate::rfb::classify(&e), &log));
                return Err(e);
            }
            if Instant::now() > end {
                kill_and_reap(child);
                crate::log!("ssh: {}", failure_summary("timeout", &self.log.lock().unwrap()));
                return Err(err(io::ErrorKind::TimedOut, tr!("ssh.timeout")));
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        *self.port.lock().unwrap() = lport;
        *self.child.lock().unwrap() = Some(child);
        Ok(())
    }

    /// Where to connect for RFB; restarts ssh if it died (network change, sleep).
    pub fn addr(&self) -> io::Result<String> {
        if self.live_addr().is_none() {
            crate::log!("ssh tunnel down, restarting");
            self.start()?;
        }
        Ok(format!("127.0.0.1:{}", self.port.lock().unwrap()))
    }

    /// Where to connect for RFB while ssh is still up; nothing (no restart) once it's gone.
    pub fn live_addr(&self) -> Option<String> {
        let alive = self.child.lock().unwrap().as_mut().is_some_and(|c| matches!(c.try_wait(), Ok(None)));
        alive.then(|| format!("127.0.0.1:{}", self.port.lock().unwrap()))
    }

    /// The Mac accepted SSH but refused the forwarded connection: Screen Sharing is off.
    pub fn vnc_refused(&self) -> bool {
        self.log.lock().unwrap().contains("open failed")
    }
}

impl Drop for Tunnel {
    fn drop(&mut self) {
        if let Some(c) = self.child.lock().unwrap().take() {
            kill_and_reap(c);
        }
        // (A reconnect opens a new one, every few seconds while waiting for a locked Mac.)
        #[cfg(windows)]
        unsafe {
            windows_sys::Win32::Foundation::CloseHandle(self.job as _);
        }
    }
}

/// The arguments that name a device to ssh, its host last.
fn target_args(c: &SshCfg) -> String {
    let mut args = vec!["-p".to_string(), c.port.to_string()];
    if !c.user.is_empty() {
        args.extend(["-l".to_string(), c.user.clone()]);
    }
    args.push(c.host.clone());
    serde_json::to_string(&args).unwrap_or_default()
}

/// The host whose login a prompt is about: "me@host's password: ", or "(me@host) ..." before a
/// text the server chose. Nothing for a question about a key, or from an older ssh that
/// passes the server's text on alone.
fn asking_host(prompt: &str) -> Option<&str> {
    let login = match prompt.strip_prefix('(') {
        Some(rest) => rest.split_once(") ")?.0,
        None => prompt.trim_end().strip_suffix("'s password:")?,
    };
    login.rsplit_once('@').map(|(_, host)| host)
}

/// Which secret answers `prompt`, if any: the password only for the device it belongs to.
/// ssh also runs this program for a jump host's questions. `resolve` gives the address ssh's
/// own settings (HostName) turn `target` into, which is the one it then shows.
fn secret_for(prompt: &str, target: &str, resolve: impl FnOnce() -> Option<String>) -> Option<&'static str> {
    match asking_host(prompt) {
        Some(host) => (host.eq_ignore_ascii_case(target) || resolve().is_some_and(|r| host.eq_ignore_ascii_case(&r))).then_some(ENV_SECRET),
        None if prompt.to_ascii_lowercase().contains("passphrase") => Some(ENV_KEYPASS),
        None => Some(ENV_SECRET),
    }
}

/// The address ssh connects to for these arguments, after its config files.
fn resolved_host(args: &[String]) -> Option<String> {
    let mut cmd = Command::new(ssh_exe()?);
    cmd.arg("-G").args(args).stdin(Stdio::null()).stderr(Stdio::null());
    let out = quiet(&mut cmd).output().ok()?;
    String::from_utf8_lossy(&out.stdout).lines().find_map(|l| l.strip_prefix("hostname ").map(|h| h.trim().to_string()))
}

/// `itda --askpass <prompt>`: ssh asks for a secret; answer from the environment.
pub fn askpass(prompt: &str) -> i32 {
    let p = prompt.to_ascii_lowercase();
    if p.contains("yes/no") || std::env::var("SSH_ASKPASS_PROMPT").as_deref() == Ok("confirm") {
        if std::env::var(ENV_HOST_KEY).ok().and_then(|key| serde_json::from_str::<HostKey>(&key).ok())
            .is_some_and(|key| accepts_host_key(prompt, &key))
        {
            println!("yes");
            return 0;
        }
        return 1;
    }
    let args: Vec<String> = std::env::var(ENV_TARGET).ok().and_then(|a| serde_json::from_str(&a).ok()).unwrap_or_default();
    let target = args.last().map_or("", String::as_str);
    let Some(name) = secret_for(prompt, target, || resolved_host(&args)) else { return 1 };
    let secret = std::env::var(name).unwrap_or_default();
    if secret.is_empty() {
        return 1;
    }
    println!("{secret}");
    0
}

/// Forget the stored host key for `host:port` (after the user confirmed it really changed).
pub fn forget_host_key(name: &str) {
    let Some(ssh) = ssh_exe() else { return };
    let keygen = ssh.with_file_name(if cfg!(windows) { "ssh-keygen.exe" } else { "ssh-keygen" });
    for file in known_hosts_files().into_iter().filter(|f| f.is_file()) {
        let mut cmd = Command::new(&keygen);
        cmd.args(["-R", name, "-f"]).arg(file).stdout(Stdio::null()).stderr(Stdio::null());
        let _ = quiet(&mut cmd).status();
    }
}

#[cfg(test)]
mod tests {
    /// A dropped tunnel kills its ssh and reaps it: nothing left behind as `<defunct>`.
    #[cfg(unix)]
    #[test]
    fn dropped_tunnel_leaves_no_zombie() {
        use super::*;
        let gone = |pid: u32| {
            // `ps` still lists a zombie (state Z); a reaped process isn't listed at all.
            let out = Command::new("/bin/ps").args(["-o", "stat=", "-p", &pid.to_string()]).output().unwrap();
            String::from_utf8_lossy(&out.stdout).trim().is_empty()
        };
        let wait_gone = |pid: u32| {
            let until = Instant::now() + Duration::from_secs(5);
            while !gone(pid) {
                assert!(Instant::now() < until, "child {pid} not reaped");
                std::thread::sleep(Duration::from_millis(20));
            }
        };
        let cfg = SshCfg { host: String::new(), port: 22, user: String::new(), pass: String::new(), vnc_port: 5900, key: String::new(), key_pass: String::new(), key_alias: String::new() };
        let child = Command::new("/bin/sleep").arg("30").spawn().unwrap();
        let pid = child.id();
        let t = Tunnel { cfg, child: Mutex::new(Some(child)), port: Mutex::new(0), log: Arc::new(Mutex::new(String::new())) };
        drop(t);
        wait_gone(pid);
        // The startup-timeout path, and helpers nobody waits for, likewise.
        let child = Command::new("/bin/sleep").arg("30").spawn().unwrap();
        let pid = child.id();
        kill_and_reap(child);
        wait_gone(pid);
        let child = Command::new("/usr/bin/true").spawn().unwrap();
        let pid = child.id();
        reap_detached(child);
        wait_gone(pid);
    }

    #[test]
    fn ssh_logging_only_exposes_fixed_labels_and_allowed_methods() {
        assert_eq!(tunnel_event("arbitrary text sent by the server"), None);
        assert_eq!(tunnel_event("debug1: identity file /private/fixture"), None);
        assert_eq!(tunnel_event("debug1: Local forwarding listening on 127.0.0.1 port 52117.").as_deref(), Some("local forwarding ready"));
        assert_eq!(tunnel_event("channel 3: open failed: connect failed: Connection refused").as_deref(), Some("channel 3: open failed: connect failed (refused)"));
        assert_eq!(tunnel_event("channel 3: open failed: connect failed: redacted-user /private/fixture").as_deref(), Some("channel 3: open failed: connect failed (other)"));
        assert_eq!(tunnel_event("channel redacted-user: open failed: connect failed"), None);
        let auth = "debug1: identity file /private/fixture\nredacted-user@h: Permission denied (publickey,password,redacted-user,/private/fixture).";
        let kind = crate::rfb::classify(&classify(auth));
        assert_eq!(failure_summary(kind, auth), "failure kind=ssh_auth auth_methods=publickey,password");
        assert_eq!(failure_summary("ssh_auth_too_many", "debug1: Authentications that can continue: gssapi-with-mic,private"), "failure kind=ssh_auth_too_many auth_methods=gssapi-with-mic");
        assert_eq!(failure_summary("timeout", "error: /private/fixture"), "failure kind=timeout auth_methods=unknown");
    }

    #[test]
    fn host_key_alias_names_the_port_like_known_hosts() {
        assert_eq!(super::host_key_name("jiun-home.tail.ts.net", 22), "jiun-home.tail.ts.net");
        assert_eq!(super::host_key_name("jiun-home.tail.ts.net", 2222), "[jiun-home.tail.ts.net]:2222");
        assert_eq!(super::host_key_name("fd7a::1", 2222), "[fd7a::1]:2222");
    }

    #[test]
    fn known_hosts_paths_with_spaces_stay_whole() {
        let mac = PathBuf::from("/Users/a/Library/Application Support/Itda/known_hosts");
        assert_eq!(known_hosts_option(&[mac.clone()]), "UserKnownHostsFile=\"/Users/a/Library/Application Support/Itda/known_hosts\"");
        assert_eq!(known_hosts_option(&[mac, PathBuf::from("/Users/a/Library/Application")]), "UserKnownHostsFile=\"/Users/a/Library/Application Support/Itda/known_hosts\" \"/Users/a/Library/Application\"");
        assert_eq!(known_hosts_option(&[PathBuf::from(r"C:\Users\A B\AppData\Roaming\Itda\known_hosts")]), r#"UserKnownHostsFile="C:\\Users\\A B\\AppData\\Roaming\\Itda\\known_hosts""#);
    }

    use super::*;

    /// A closed tunnel leaves no job handle behind.
    #[cfg(windows)]
    #[test]
    fn dropped_tunnels_leak_no_handles() {
        use windows_sys::Win32::System::Threading::{GetCurrentProcess, GetProcessHandleCount};
        let count = || unsafe {
            let mut n = 0;
            assert_ne!(GetProcessHandleCount(GetCurrentProcess(), &mut n), 0);
            n
        };
        let before = count();
        for _ in 0..2000 {
            drop(Tunnel { cfg: cfg("", "h"), child: Mutex::new(None), port: Mutex::new(0), log: Default::default(), job: job() });
        }
        // (Other tests open and close a few meanwhile.)
        assert!(count() < before + 1000, "{before} handles, then {}", count());
    }

    #[test]
    fn a_password_goes_only_to_the_device_it_belongs_to() {
        let ask = |prompt: &str| secret_for(prompt, "Mac.local", || Some("10.0.0.7".into()));
        // The device, by the name given or the address ssh's settings have for it.
        assert_eq!(ask("me@mac.local's password: "), Some(ENV_SECRET));
        assert_eq!(ask("me@outlook.com@10.0.0.7's password: "), Some(ENV_SECRET));
        assert_eq!(ask("(me@mac.local) Password:"), Some(ENV_SECRET));
        // A jump host on the way, whatever it says.
        assert_eq!(ask("me@jump.example's password: "), None);
        assert_eq!(ask("(me@jump.example) Password:"), None);
        assert_eq!(ask("(me@jump.example) me@mac.local's password: "), None);
        assert_eq!(ask("(me@jump.example) Enter passphrase for key 'a': "), None);
        // A key's own question, not a server's text about one.
        assert_eq!(ask("Enter passphrase for key '/k/id': "), Some(ENV_KEYPASS));
        assert_eq!(ask("(me@mac.local) Enter passphrase for key 'a': "), Some(ENV_SECRET));
        // An older ssh doesn't say who asks.
        assert_eq!(ask("Password:"), Some(ENV_SECRET));
        // Nobody is taken for the device when ssh can't say what its address is.
        assert_eq!(secret_for("me@h's password: ", "mac", || None), None);
        let c = SshCfg { port: 2222, ..cfg("me", "mac.local") };
        assert_eq!(target_args(&c), r#"["-p","2222","-l","me","mac.local"]"#);
        assert_eq!(target_args(&cfg("", "mac.local")), r#"["-p","22","mac.local"]"#);
    }

    #[test]
    fn host_split() {
        assert_eq!(split_host("mac.local", 5900), ("mac.local".into(), 5900));
        assert_eq!(split_host("10.0.0.2:5901", 5900), ("10.0.0.2".into(), 5901));
        assert_eq!(split_host("[fe80::1]:22", 5900), ("fe80::1".into(), 22));
        assert_eq!(split_host("fe80::1", 5900), ("fe80::1".into(), 5900));
    }

    fn cfg(user: &str, host: &str) -> SshCfg {
        SshCfg { host: host.into(), port: 22, user: user.into(), pass: String::new(), vnc_port: 5900, key: String::new(), key_pass: String::new(), key_alias: String::new() }
    }

    /// The account is its own argument: '@' in it (me@outlook.com) is fine, and the
    /// destination is the host alone, as it was before the file-transfer refactor accepted it.
    #[test]
    fn account_with_at_sign() {
        let c = cfg("me@outlook.com", "pc.local");
        assert_eq!(ssh_target(&c).unwrap(), "pc.local");
        if let Ok(cmd) = ssh_command(&c) {
            let args: Vec<String> = cmd.get_args().map(|a| a.to_string_lossy().into_owned()).collect();
            let at = args.iter().position(|a| a == "-l").expect("-l");
            assert_eq!(args[at + 1], "me@outlook.com");
            assert!(!args.iter().any(|a| a.contains("@pc.local")));
        }
        assert!(ssh_command(&cfg("", "pc.local")).map_or(true, |c| !c.get_args().any(|a| a == "-l")));
        for (u, h) in [("-oProxyCommand=x", "pc"), ("me", "-oProxyCommand=x"), ("me", "a@b"), ("me", "pc host"), ("me\n", "pc"), ("me", "")] {
            assert!(ssh_target(&cfg(u, h)).is_err(), "{u:?} {h:?}");
        }
    }

    #[test]
    fn probes_offer_only_an_unknown_negotiated_sha256_key() {
        let fp = format!("SHA256:{}", "a".repeat(43));
        let debug = format!("debug1: Server host key: ssh-ed25519 {fp}\n");
        let unknown = "No ED25519 host key is known for [::1]:2222 and you have requested strict checking.";
        let log = format!("{debug}{unknown}\nHost key verification failed.");
        assert_eq!(unknown_host_key(&log), Some(HostKey { host: "[::1]:2222".into(), fingerprint: fp }));
        assert!(unknown_host_key(unknown).is_none());
        assert_eq!(crate::rfb::classify(&classify(&log)), "ssh_unknown_key");
        assert_eq!(crate::rfb::classify(&classify(&format!("{log}\nREMOTE HOST IDENTIFICATION HAS CHANGED"))), "ssh_hostkey");
        assert_eq!(crate::rfb::classify(&classify("Host key verification failed.")), "ssh_unconfirmed");
        assert!(unknown_host_key(&format!("{log}\nREMOTE HOST IDENTIFICATION HAS CHANGED")).is_none());
        assert!(unknown_host_key(&format!("{log}\nREVOKED HOST KEY DETECTED")).is_none());
        assert!(unknown_host_key(&log.replace("SHA256:", "MD5:")).is_none());
    }

    #[test]
    fn approval_only_authorizes_the_same_key_for_the_same_known_hosts_name() {
        let key = HostKey { host: "[nas.local]:2222".into(), fingerprint: format!("SHA256:{}", "a".repeat(43)) };
        let prompt = format!("The authenticity of host '[nas.local]:2222 ([192.0.2.2]:2222)' can't be established.\nED25519 key fingerprint is: {}.\nAre you sure you want to continue connecting (yes/no/[fingerprint])? ", key.fingerprint);
        assert!(accepts_host_key(&prompt, &key));
        assert!(accepts_host_key(&prompt.replace("is: ", "is "), &key));
        assert!(!accepts_host_key(&prompt.replace("nas.local", "other.local"), &key));
        assert!(!accepts_host_key(&prompt.replace("2222", "22"), &key));
        assert!(!accepts_host_key(&prompt.replace(&key.fingerprint, &format!("SHA256:{}", "b".repeat(43))), &key));
        assert!(!accepts_host_key("Warning: the host key for this name differs from the key for its IP", &key));
        if let Ok(cmd) = ssh_command(&cfg("", "nas.local")) {
            assert!(cmd.get_args().any(|arg| arg == "StrictHostKeyChecking=yes"));
            assert!(!cmd.get_args().any(|arg| arg == "StrictHostKeyChecking=accept-new"));
        }
    }

    #[test]
    fn errors_are_classified() {
        assert_eq!(classify("debug1: x\nuser@h: Permission denied (publickey,password).").kind(), io::ErrorKind::PermissionDenied);
        assert!(classify("ssh: connect to host h port 22: Connection refused").to_string().contains("원격 로그인"));
        assert!(classify("@@@ WARNING: REMOTE HOST IDENTIFICATION HAS CHANGED! @@@").to_string().contains("호스트 키"));
        assert!(classify("ssh: Could not resolve hostname nope: 알려진 호스트가 없습니다.").to_string().contains("찾을 수 없습니다"));
    }

    #[test]
    fn ssh_auth_hints_require_evidence_and_hide_raw_details() {
        let publickey = "user@host: Permission denied (publickey).";
        let mixed = "user@host: Permission denied (publickey,password).";
        let samples = [
            (String::from(publickey), "ssh_auth_publickey"),
            (format!("debug1: Offering public key: fixture-only\n{publickey}"), "ssh_auth_key_rejected"),
            (format!("Load key \"fixture-only\": incorrect passphrase supplied to decrypt private key\n{publickey}"), "ssh_auth_passphrase"),
            (format!("sign_and_send_pubkey: signing failed for fixture-only from agent: agent refused operation\n{publickey}"), "ssh_auth_agent"),
            (format!("Permission denied, please try again.\n{mixed}"), "ssh_auth_password"),
            (format!("debug1: Next authentication method: password\ndebug1: Authentications that can continue: publickey,password\n{mixed}"), "ssh_auth_password"),
            (format!("debug1: Next authentication method: password\n{mixed}"), "ssh_auth"),
            (String::from("Received disconnect from host port 22:2: Too many authentication failures\nDisconnected from host port 22"), "ssh_auth_too_many"),
            (format!("Account fixture-only not allowed to log in.\n{mixed}"), "ssh_auth_account"),
            (format!("debug1: Offering public key: fixture-only\n{mixed}"), "ssh_auth"),
            (String::from("user@host: Permission denied (password)."), "ssh_auth"),
        ];
        for (stderr, expected) in samples {
            let error = classify(&stderr);
            assert_eq!(crate::rfb::classify(&error), expected, "{stderr}");
            assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
            assert!(!error.to_string().contains("fixture-only"));
        }
    }
}
