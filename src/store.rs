//! Persistent data in %APPDATA%\Itda (macOS: ~/Library/Application Support/Itda): the
//! address book (hosts.json), app settings (settings.json) and thumbnails. ITDA_DATA_DIR
//! overrides the parent directory on both platforms. Passwords live in
//! Windows Credential Manager (macOS: the login Keychain). Only the home process (on macOS,
//! the gateway) writes these files.

use serde::{Deserialize, Serialize};
use std::path::PathBuf;

/// A deliberately separate configuration; an empty override is treated as unset.
pub fn override_base() -> Option<PathBuf> {
    std::env::var_os("ITDA_DATA_DIR").filter(|p| !p.is_empty()).map(PathBuf::from)
}
pub fn isolated() -> bool {
    override_base().is_some() || std::env::var_os("ITDA_TEST_HTTP").is_some()
}

pub fn dir() -> PathBuf {
    static DIR: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
    DIR.get_or_init(|| {
        #[cfg(windows)]
        let base = override_base()
            .or_else(|| std::env::var_os("APPDATA").map(PathBuf::from))
            .unwrap_or_else(std::env::temp_dir);
        #[cfg(not(windows))]
        let base = override_base()
            .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join("Library/Application Support")))
            .unwrap_or_else(std::env::temp_dir);
        let d = base.join(crate::APP);
        // The app was called mvnc before: carry its data over once.
        let old = base.join("mvnc");
        if !d.exists() && old.is_dir() && std::fs::rename(&old, &d).is_ok() {
            crate::log!("moved {} -> {}", old.display(), d.display());
        }
        let _ = std::fs::create_dir_all(&d);
        d
    })
    .clone()
}

/// The connection's last screen, saved by its session.
pub fn thumb_path(id: &str) -> PathBuf {
    let d = dir().join("thumbs");
    let _ = std::fs::create_dir_all(&d);
    d.join(format!("{id}.png"))
}

/// A picture the user chose for the card, to tell devices apart.
pub fn custom_thumb_path(id: &str) -> PathBuf {
    thumb_path(id).with_extension("custom.png")
}

/// What the card shows: the chosen picture, else the last screen.
pub fn shown_thumb_path(id: &str) -> PathBuf {
    Some(custom_thumb_path(id)).filter(|p| p.is_file()).unwrap_or_else(|| thumb_path(id))
}

pub fn remove_thumbs(id: &str) {
    let _ = std::fs::remove_file(thumb_path(id));
    let _ = std::fs::remove_file(custom_thumb_path(id));
}

/// Per-connection viewer options.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq)]
#[serde(default)]
pub struct HostOpts {
    /// 1:1 pixels with scrollbars instead of fit-to-window.
    pub actual: bool,
    pub fullscreen: bool,
    pub view_only: bool,
    /// Ctrl ↔ Cmd.
    pub swap: bool,
    /// Korean/English key sends Caps Lock (else Ctrl+Space).
    pub hangul_caps: bool,
    pub clipboard: bool,
    pub reconnect: bool,
    pub stats: bool,
    /// Remote Desktop (and VNC servers that allow it) follow the window's size.
    pub resize: bool,
    /// How the remote screen is divided for one-display views and per-display windows:
    /// 0 = the displays the server reports (one desktop if it reports none), or a manual
    /// split of the framebuffer into screen regions — 1 = two side by side, 2 = two stacked,
    /// 3 = three side by side, 4 = 2×2. Manual regions are not detected monitors.
    pub monitor_layout: u8,
    /// What a multi-display remote opens as: 0 = one display (monitor_id, else the first),
    /// 1 = all of them in one window, 2 = one window per display.
    pub monitor_mode: u8,
    /// The display picked for mode 0: the server's screen id, or for a manual split the
    /// region's index (0-based). None = the first.
    pub monitor_id: Option<u32>,
    /// Per-display windows (mode 2) open full screen, each on its monitor.
    pub monitor_fullscreen: bool,
    /// Play the remote machine's sound (web viewer; Itda's own servers).
    pub audio: bool,
    /// Remote Desktop through Itda on a Mac: that Mac's ~/Itda folder is a drive on the PC.
    pub drive: bool,
}

impl Default for HostOpts {
    fn default() -> Self {
        HostOpts {
            actual: false,
            fullscreen: false,
            view_only: false,
            swap: false,
            hangul_caps: false,
            clipboard: true,
            reconnect: true,
            stats: false,
            resize: true,
            monitor_layout: 0,
            monitor_mode: 0,
            monitor_id: None,
            monitor_fullscreen: false,
            audio: false,
            drive: false,
        }
    }
}

/// SSH tunnel settings (the Mac's Remote Login).
#[derive(Serialize, Deserialize, Clone, Default, Debug, PartialEq)]
#[serde(default)]
pub struct Ssh {
    pub on: bool,
    /// Empty = the Mac account name.
    pub user: String,
    /// 0 = 22.
    pub port: u16,
}

#[derive(Serialize, Deserialize, Clone, Default, Debug)]
#[serde(default)]
pub struct Host {
    pub id: String,
    /// Display name; empty = use the address.
    pub name: String,
    /// Address, optionally with :port.
    pub host: String,
    pub user: String,
    /// The groups joined with ", " (what versions before `groups` read and wrote).
    pub group: String,
    /// Groups this connection is listed under (any number).
    pub groups: Vec<String>,
    pub favorite: bool,
    /// Unix seconds of the last successful connection (0 = never).
    pub last_used: u64,
    /// Server-reported desktop name and size from the last connection.
    pub remote_name: String,
    pub remote_size: String,
    pub opts: HostOpts,
    pub ssh: Ssh,
    /// Shared account to sign in with (empty = this connection's own name/password).
    pub account: String,
    /// "" = VNC (Mac Screen Sharing, Itda sharing, any VNC server); "rdp" = Windows Remote Desktop.
    pub kind: String,
    /// What the device is, for wording and defaults: "mac" | "windows" | "linux" ("" = Mac, from
    /// before this was stored).
    pub os: String,
    /// Files use a separate login/connection from the remote screen.
    pub files: crate::files::Options,
    /// Itda's high-performance sharing set up on this Mac (reached over SSH).
    pub hp: Hp,
    /// Its address on the local network (no port), tried when `host` doesn't answer, e.g. a
    /// Tailscale name while Tailscale is down there. Learned from Tailscale's direct path.
    pub lan: String,
    /// Set while connecting at `lan`: the device's own name, whose identity it must show.
    #[serde(skip)]
    pub key_alias: String,
}

#[derive(Serialize, Deserialize, Clone, Default, Debug, PartialEq)]
#[serde(default)]
pub struct Hp {
    pub on: bool,
    /// Its port on the Mac (127.0.0.1 there); 0 = 5910.
    pub port: u16,
    /// Sharper: the screen at its native (Retina) pixels rather than in points; slower to encode.
    pub native: bool,
    /// Cover that Mac's own screens while connected (and lock it after).
    pub curtain: bool,
}

impl Host {
    /// Groups from `groups`, else from the old comma-separated `group`: trimmed, without
    /// empties or repeats; `group` follows them.
    pub fn normalize_groups(&mut self) {
        let from = if self.groups.is_empty() { self.group.split(',').map(str::to_string).collect() } else { std::mem::take(&mut self.groups) };
        let mut seen = std::collections::HashSet::new();
        self.groups = from.into_iter().map(|g| g.trim().chars().take(40).collect::<String>()).filter(|g| !g.is_empty() && seen.insert(g.to_lowercase())).collect();
        self.group = self.groups.join(", ");
    }

    pub fn is_rdp(&self) -> bool {
        self.kind == "rdp"
    }

    /// Reached only for its files (SFTP), with no screen: a headless server, say. Its own login
    /// is the SSH one. Versions before this kind treat it as a VNC device and keep it as is.
    pub fn is_files(&self) -> bool {
        self.kind == "files"
    }

    /// The SSH port a files-only device answers on: the files setting, the port written with
    /// its address, its SSH setting, else 22.
    pub fn files_port(&self) -> u16 {
        let given = crate::tunnel::split_host(self.host.trim(), 0).1;
        [self.files.port, given, self.ssh.port].into_iter().find(|&p| p != 0).unwrap_or(22)
    }

    /// Where this device answers, without ports: its address and its LAN one (lowercase).
    fn places(&self) -> Vec<String> {
        let (h, _) = crate::tunnel::split_host(self.host.trim(), 5900);
        [h, self.lan.trim().to_string()].into_iter().filter(|p| !p.is_empty()).map(|p| p.to_lowercase()).collect()
    }

    /// The saved connection whose high-performance sharing reaches this Mac: this one when it's
    /// on here, else another saved for the same Mac (same address or LAN address) that has it.
    /// A Mac saved twice, by its Tailscale name with it on and by its LAN address without,
    /// otherwise gets Screen Sharing's heavier stream from the second.
    pub fn hp_route<'a>(&'a self, hosts: &'a [Host]) -> Option<&'a Host> {
        let mac = |h: &Host| !h.is_rdp() && (h.os.is_empty() || h.os == "mac");
        if !mac(self) {
            return None;
        }
        if self.hp.on {
            return Some(self);
        }
        // Only the Mac's own Screen Sharing (5900): another port there is some other server.
        if crate::tunnel::split_host(self.host.trim(), 5900).1 != 5900 {
            return None;
        }
        let here = self.places();
        hosts.iter().find(|h| h.id != self.id && h.hp.on && mac(h) && h.places().iter().any(|p| here.contains(p)))
    }

    pub(crate) fn hp_ssh_port(&self) -> u16 {
        [self.ssh.port, self.files.port].into_iter().find(|&port| port != 0).unwrap_or(22)
    }

    /// Where a screen connection other than Remote Desktop is first answered.
    fn probe_addr(&self, address: &str) -> String {
        let t = address.trim();
        if self.ssh.on || self.hp.on {
            let (host, _) = crate::tunnel::split_host(t, 5900);
            let port = if self.hp.on && self.files.host.is_empty() {
                self.hp_ssh_port()
            } else {
                if self.ssh.port == 0 { 22 } else { self.ssh.port }
            };
            if host.contains(':') { format!("[{host}]:{port}") } else { format!("{host}:{port}") }
        } else {
            crate::rfb::addr(t)
        }
    }

    /// Probe the same RDP endpoint that the connector resolves, including IPv6 interface scopes.
    pub fn answers_at(&self, address: &str) -> bool {
        if self.is_rdp() {
            let (host, port) = crate::rdp::split_endpoint(address);
            answers((host.as_str(), port))
        } else {
            answers(self.probe_addr(address))
        }
    }

    /// This host at its LAN address (keeping any port given with `host`), bound to the
    /// identity it has at its own address (`key_alias`).
    pub fn at_lan(&self) -> Host {
        let (name, port) = crate::tunnel::split_host(&self.host, 0);
        let lan = self.lan.trim();
        let mut h = self.clone();
        h.host = if port == 0 { lan.to_string() } else if lan.contains(':') { format!("[{lan}]:{port}") } else { format!("{lan}:{port}") };
        h.key_alias = name;
        h
    }

    /// Can a screen connection go to the LAN address and still check it is this device?
    /// Over SSH (its trusted host key, also for HP) or, on macOS, Remote Desktop with a server
    /// key seen at its own address. Never plain VNC: nothing there proves who answers.
    pub fn lan_fallback(&self) -> bool {
        cfg!(target_os = "macos") && !self.lan.trim().is_empty() && (self.ssh.on || self.hp.on || (self.is_rdp() && rdp_key(&self.id).is_some()))
    }

    /// The host to connect to: itself, or at its LAN address when only that answers (and
    /// the device there can be checked, see lan_fallback). Waits up to ANSWER for each.
    pub fn reachable(&self) -> Host {
        if !self.lan_fallback() || self.answers_at(&self.host) {
            return self.clone();
        }
        let alt = self.at_lan();
        if alt.answers_at(&alt.host) {
            crate::log!("{}: not answering, trying its LAN address {}", self.host, alt.host);
            return alt;
        }
        self.clone()
    }
}

const ANSWER: std::time::Duration = std::time::Duration::from_millis(1500);

/// Does something accept a TCP connection at `addr` ("host:port") soon?
pub fn answers(addr: impl std::net::ToSocketAddrs) -> bool {
    addr.to_socket_addrs().is_ok_and(|mut it| it.any(|sa| std::net::TcpStream::connect_timeout(&sa, ANSWER).is_ok()))
}

/// The Remote Desktop server key (SHA-256, hex) each saved host had when last reached at its
/// own address: the LAN address must show the same one before a login goes there.
fn rdp_keys() -> std::io::Result<std::collections::HashMap<String, String>> {
    match std::fs::read(dir().join("rdp-keys.json")) {
        Ok(bytes) => serde_json::from_slice(&bytes).map_err(std::io::Error::other),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Default::default()),
        Err(e) => Err(e),
    }
}

static RDP_KEYS: std::sync::Mutex<()> = std::sync::Mutex::new(());

pub fn rdp_key(id: &str) -> Option<String> {
    try_rdp_key(id).ok().flatten()
}

pub fn try_rdp_key(id: &str) -> std::io::Result<Option<String>> {
    Ok(rdp_keys()?.remove(id))
}

/// Forget the key so the owner can verify a replacement on the next connection.
pub fn forget_rdp_key(id: &str) {
    let _lock = RDP_KEYS.lock().unwrap();
    if let Err(e) = (|| {
        let mut keys = rdp_keys()?;
        if keys.remove(id).is_some() {
            write_json("rdp-keys.json", &keys)?;
        }
        Ok::<_, std::io::Error>(())
    })() {
        crate::log!("RDP key not removed: {e}");
    }
}

pub fn set_rdp_key(id: &str, key: &str) -> std::io::Result<()> {
    let _lock = RDP_KEYS.lock().unwrap();
    let mut keys = rdp_keys()?;
    match keys.get(id) {
        Some(current) if current == key => Ok(()),
        Some(_) => Err(crate::rfb::kinded(std::io::ErrorKind::PermissionDenied, "rdp_changed_key", tr!("rdp.keyChanged"))),
        None => {
            keys.insert(id.to_string(), key.to_string());
            write_json("rdp-keys.json", &keys)
        }
    }
}

/// Credentials shared by several connections (one Mac account on many Macs).
#[derive(Serialize, Deserialize, Clone, Default, Debug)]
#[serde(default)]
pub struct Account {
    pub id: String,
    pub name: String,
    /// Mac account short name.
    pub user: String,
    /// Private key file for SSH (empty = ssh's defaults and agent).
    pub ssh_key: String,
}

/// What a connection actually signs in with.
#[derive(Clone, Default, Debug)]
pub struct Login {
    pub user: String,
    pub pass: Option<String>,
    pub ssh_key: String,
    pub key_pass: Option<String>,
}

pub fn resolve(h: &Host, accounts: &[Account]) -> Login {
    match accounts.iter().find(|a| !h.account.is_empty() && a.id == h.account) {
        Some(a) => Login {
            user: a.user.clone(),
            pass: get_password(&acct_key(&a.id)),
            ssh_key: a.ssh_key.clone(),
            key_pass: get_password(&acct_keypass(&a.id)),
        },
        None => Login { user: h.user.clone(), pass: get_password(&h.id), ..Login::default() },
    }
}

/// Credential Manager keys for an account's secrets.
pub fn acct_key(id: &str) -> String {
    format!("acct-{id}")
}
pub fn acct_keypass(id: &str) -> String {
    format!("acctkey-{id}")
}

pub fn load_accounts() -> Vec<Account> {
    std::fs::read(dir().join("accounts.json")).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default()
}

/// Save the accounts, reporting a failed write (the file then keeps its previous contents).
pub fn try_save_accounts(a: &[Account]) -> std::io::Result<()> {
    write_json("accounts.json", a)
}

impl Host {
    pub fn label(&self) -> &str {
        if self.name.is_empty() { &self.host } else { &self.name }
    }
}

#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(default)]
pub struct Settings {
    /// "system" | "light" | "dark"
    pub theme: String,
    /// Interface language: "auto" (the system's) | "ko" | "en". See i18n.rs.
    pub lang: String,
    /// Closing the home window keeps Itda in the tray.
    pub tray: bool,
    pub thumbnails: bool,
    pub notify: bool,
    /// Viewer hotkey modifiers: "ctrl_alt" | "ctrl_shift"
    pub hotkey: String,
    /// In-session toolbar: "auto" (slides in at the top edge) | "pinned" | "hidden"
    pub toolbar: String,
    /// How far a wheel notch scrolls a Mac: "normal" (Windows' lines per notch) | "fast" (×2) | "faster" (×3)
    pub mac_scroll: String,
    /// Rolling the wheel quickly scrolls a Mac further, like a Mac's own mouse.
    pub scroll_accel: bool,
    /// Windows viewer: decode H.264 video on the graphics card (DXVA) instead of the CPU.
    /// Experimental, off by default; falls back to software whenever the GPU can't.
    pub gpu_decode: bool,
    /// Home layout: "grid" | "list"
    pub view: String,
    /// Shown the "still running in the tray" notice once.
    pub tray_hint_shown: bool,
    /// Home and file window zoom in percent (Ctrl +/-, Ctrl+wheel).
    pub zoom: u16,
    /// The first-run guide was finished or skipped.
    pub onboarded: bool,
    /// Options for new connections.
    pub defaults: HostOpts,
    /// Web viewer: other devices open the address book in a browser.
    pub web: Web,
    /// Share this PC: a VNC server for other devices.
    pub share: Share,
    /// Tell other Itdas on the network that Itda runs here (Bonjour `_itda._tcp`).
    pub announce: bool,
    /// Look for a newer release at launch and once a day (installing still asks).
    pub auto_update: bool,
    /// Start Itda (in the notification area on Windows) when the person here logs in.
    pub login_start: bool,
    /// Connect by code (code.rs): off until the person has read what it sends to whom.
    pub code_connect: bool,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(default)]
pub struct Share {
    pub on: bool,
    pub port: u16,
    /// Ask the person at this PC before each viewer gets in.
    pub ask: bool,
    /// ...except devices on this network or this tailnet: the password alone lets them in.
    pub trust_near: bool,
    /// A Mac's ⌘ acts as Ctrl on this PC.
    pub cmd_as_ctrl: bool,
    pub view_only: bool,
}

impl Default for Share {
    fn default() -> Self {
        // Nearby trust is off for new installs: an address range doesn't prove a device is
        // yours (shared Wi-Fi). Settings saved before keep their own choice.
        Share { on: false, port: 5900, ask: true, trust_near: false, cmd_as_ctrl: true, view_only: false }
    }
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(default)]
pub struct Web {
    pub on: bool,
    pub port: u16,
    pub allow_edits: bool,
    pub restrict_devices: bool,
    pub allowed_hosts: Vec<String>,
}

impl Default for Web {
    fn default() -> Self {
        Web { on: false, port: 8780, allow_edits: true, restrict_devices: false, allowed_hosts: Vec::new() }
    }
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            theme: "system".into(),
            lang: "auto".into(),
            tray: true,
            thumbnails: true,
            notify: true,
            hotkey: "ctrl_alt".into(),
            toolbar: "auto".into(),
            mac_scroll: "fast".into(),
            scroll_accel: true,
            gpu_decode: false,
            view: "grid".into(),
            tray_hint_shown: false,
            zoom: 100,
            onboarded: false,
            defaults: HostOpts::default(),
            web: Web::default(),
            share: Share::default(),
            announce: true,
            auto_update: true,
            login_start: false, code_connect: false,
        }
    }
}

pub fn now() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

pub fn new_id() -> String {
    let mut b = [0u8; 6];
    let _ = getrandom::getrandom(&mut b);
    b.iter().map(|x| format!("{x:02x}")).collect()
}

/// Replace `name` in the data folder with `data` in one step: either the new contents are
/// on disk when this returns Ok, or the file keeps its previous contents.
fn write_atomic(name: &str, data: &[u8]) -> std::io::Result<()> {
    write_atomic_in(&dir(), name, data)
}

fn write_atomic_in(d: &std::path::Path, name: &str, data: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    std::fs::create_dir_all(d)?;
    let mut random = [0; 16];
    getrandom::getrandom(&mut random).map_err(std::io::Error::other)?;
    let tmp = d.join(format!(".{name}.{:032x}.tmp", u128::from_le_bytes(random)));
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut f = options.open(&tmp)?;
    let result = (|| {
        f.write_all(data)?;
        f.sync_all()?;
        drop(f);
        std::fs::rename(&tmp, d.join(name))
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    result
}

/// Why the settings or the address book weren't saved, as shown on screen. The file window's
/// words speak of "this folder or file" and of refreshing the list; here the person chose no
/// folder, so a write the system refused names Itda's own.
pub fn save_error_text(e: &std::io::Error) -> String {
    use std::io::ErrorKind as K;
    const FOLDER: &str = if cfg!(windows) { r"%APPDATA%\Itda" } else { "~/Library/Application Support/Itda" };
    let refused = match e.raw_os_error() {
        Some(1) if cfg!(target_os = "macos") => true, // EPERM: a locked file or folder
        Some(32 | 33) if cfg!(windows) => true,       // sharing and lock violations
        Some(_) => matches!(e.kind(), K::PermissionDenied | K::NotFound | K::AlreadyExists | K::NotADirectory | K::IsADirectory),
        None => false, // written for the screen already
    };
    if refused { tr!("store.folderRefused", folder = FOLDER) } else { crate::files::error_text(e) }
}

/// Serialize then write atomically; a value that can't be serialized never empties the file.
fn write_json<T: Serialize + ?Sized>(name: &str, value: &T) -> std::io::Result<()> {
    let data = serde_json::to_vec_pretty(value).map_err(std::io::Error::other)?;
    write_atomic(name, &data)
}

pub fn load_settings() -> Settings {
    std::fs::read(dir().join("settings.json"))
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_else(migrate_settings)
}

/// Save the settings, reporting a failed write (the file then keeps its previous contents).
pub fn try_save_settings(s: &Settings) -> std::io::Result<()> {
    write_json("settings.json", s)
}

/// [`try_save_settings`] for callers with nobody to tell: a failure is logged.
pub fn save_settings(s: &Settings) {
    if let Err(e) = try_save_settings(s) {
        crate::log!("settings.json not saved: {e}");
    }
}

pub fn load_hosts() -> Vec<Host> {
    match std::fs::read(dir().join("hosts.json")) {
        Ok(b) => serde_json::from_slice::<Vec<Host>>(&b).map(|mut hs| {
            hs.iter_mut().for_each(Host::normalize_groups);
            hs
        }).unwrap_or_else(|e| {
            // Never let the next save silently replace an address book we failed to read.
            let bad = dir().join(format!("hosts.json.bad-{}", now()));
            crate::log!("hosts.json unreadable ({e}); kept as {}", bad.display());
            let _ = std::fs::rename(dir().join("hosts.json"), bad);
            Vec::new()
        }),
        Err(_) => {
            let hosts = migrate_hosts();
            if !hosts.is_empty() {
                save_hosts(&hosts);
            }
            hosts
        }
    }
}

/// Save the address book, reporting a failed write (the file then keeps its previous contents).
pub fn try_save_hosts(hosts: &[Host]) -> std::io::Result<()> {
    write_json("hosts.json", hosts)
}

/// [`try_save_hosts`] for callers with nobody to tell: a failure is logged.
pub fn save_hosts(hosts: &[Host]) {
    if let Err(e) = try_save_hosts(hosts) {
        crate::log!("hosts.json not saved: {e}");
    }
}

// ---------------------------------------------------------------- migration from 0.1 files

/// settings.ini (key=value) → defaults for new connections.
fn old_opts() -> HostOpts {
    let mut o = HostOpts::default();
    let txt = std::fs::read_to_string(dir().join("settings.ini")).unwrap_or_default();
    for line in txt.lines() {
        let Some((k, v)) = line.split_once('=') else { continue };
        let on = v.trim() == "1";
        match k.trim() {
            "actual" => o.actual = on,
            "stats" => o.stats = on,
            "hangul_caps" => o.hangul_caps = on,
            "no_clip" => o.clipboard = !on,
            _ => {}
        }
    }
    o
}

fn migrate_settings() -> Settings {
    Settings { defaults: old_opts(), ..Settings::default() }
}

/// hosts.txt (host\tuser\tswap) or last.txt → hosts, moving saved passwords to id-based entries.
fn migrate_hosts() -> Vec<Host> {
    let d = dir();
    let mut rows: Vec<(String, String, bool)> = Vec::new();
    if let Ok(txt) = std::fs::read_to_string(d.join("hosts.txt")) {
        for l in txt.lines() {
            let mut f = l.split('\t');
            if let Some(h) = f.next().filter(|h| !h.is_empty()) {
                rows.push((h.into(), f.next().unwrap_or("").into(), f.next() == Some("1")));
            }
        }
    } else if let Ok(txt) = std::fs::read_to_string(d.join("last.txt")) {
        let mut l = txt.lines();
        if let Some(h) = l.next().filter(|h| !h.is_empty()) {
            rows.push((h.into(), l.next().unwrap_or("").into(), l.next() == Some("1")));
        }
    }
    let base = old_opts();
    let t = now();
    rows.into_iter()
        .enumerate()
        .map(|(i, (host, user, swap))| {
            let h = Host {
                id: new_id(),
                host: host.clone(),
                user: user.clone(),
                last_used: t.saturating_sub(i as u64),
                opts: HostOpts { swap, ..base },
                ..Host::default()
            };
            let old = format!("mvnc:{user}@{host}");
            if let Some(p) = cred_read(&old) {
                set_password(&h.id, Some(&p));
                cred_delete(&old);
            }
            crate::log!("migrated host {user}@{host} -> {}", h.id);
            h
        })
        .collect()
}

// ---------------------------------------------------------------- secrets

fn target(id: &str) -> String {
    format!("Itda/{id}")
}

#[cfg(windows)]
use windows_sys::Win32::Security::Credentials::*;

#[cfg(windows)]
fn w(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
}

#[cfg(windows)]
fn cred_read_checked(target: &str) -> std::io::Result<Option<String>> {
    unsafe {
        let mut p: *mut CREDENTIALW = std::ptr::null_mut();
        if CredReadW(w(target).as_ptr(), CRED_TYPE_GENERIC, 0, &mut p) == 0 {
            let code=windows_sys::Win32::Foundation::GetLastError();
            if code==windows_sys::Win32::Foundation::ERROR_NOT_FOUND {return Ok(None);}
            return Err(std::io::Error::other(tr!("store.winReadFailed")));
        }
        let c = &*p;
        let result=if c.CredentialBlobSize==0 {Ok(String::new())} else {
            let blob=std::slice::from_raw_parts(c.CredentialBlob as *const u16,c.CredentialBlobSize as usize/2);
            String::from_utf16(blob).map_err(|_|std::io::Error::other(tr!("store.badText")))
        };
        CredFree(p as _);
        result.map(Some)
    }
}

#[cfg(windows)]
fn cred_delete(target: &str) {
    unsafe { CredDeleteW(w(target).as_ptr(), CRED_TYPE_GENERIC, 0) };
}



#[cfg(windows)]
fn cred_write(target: &str, pass: &str) {
    if let Err(e) = cred_write_checked(target, pass) {
        crate::log!("credential write {target}: {e}");
    }
}

#[cfg(windows)]
fn cred_write_checked(target: &str, pass: &str) -> std::io::Result<()> {
    let target = w(target);
    let mut blob: Vec<u16> = pass.encode_utf16().collect();
    let mut user = w(crate::APP);
    unsafe {
        let mut cred: CREDENTIALW = std::mem::zeroed();
        cred.Type = CRED_TYPE_GENERIC;
        cred.TargetName = target.as_ptr() as *mut u16;
        cred.CredentialBlobSize = (blob.len() * 2) as u32;
        cred.CredentialBlob = blob.as_mut_ptr() as *mut u8;
        cred.Persist = CRED_PERSIST_LOCAL_MACHINE;
        cred.UserName = user.as_mut_ptr();
        if CredWriteW(&cred, 0) == 0 {
            return Err(std::io::Error::other(tr!("store.winSave")));
        }
    }
    Ok(())
}

// macOS: generic passwords in the login Keychain (service "Itda", account = target), through
// the system `security` tool so no extra crates are needed.
#[cfg(not(windows))]
const KEYCHAIN_SERVICE: &str = "Itda";

#[cfg(not(windows))]
fn security(args: &[&str]) -> Option<std::process::Output> {
    std::process::Command::new("/usr/bin/security").args(args).stdin(std::process::Stdio::null()).output().ok()
}

#[cfg(not(windows))]
fn security_password(printed:&str)->std::io::Result<String> {
    let value=printed.lines().find_map(|line|line.strip_prefix("password: ")).ok_or_else(||std::io::Error::other(tr!("store.keychainReply")))?;
    if let Some(hex)=value.strip_prefix("0x") {
        let hex=hex.split_whitespace().next().unwrap_or("");
        if hex.len()%2!=0 || !hex.is_ascii(){return Err(std::io::Error::other(tr!("store.keychainFormat")));}
        let bytes=zeroize::Zeroizing::new((0..hex.len()).step_by(2).map(|i|u8::from_str_radix(&hex[i..i+2],16)).collect::<Result<Vec<_>,_>>().map_err(|_|std::io::Error::other(tr!("store.keychainFormat")))?);
        return std::str::from_utf8(&bytes).map(str::to_owned).map_err(|_|std::io::Error::other(tr!("store.badText")));
    }
    if value.is_empty(){return Ok(String::new());}
    value.strip_prefix('"').and_then(|v|v.strip_suffix('"')).map(str::to_owned).ok_or_else(||std::io::Error::other(tr!("store.keychainFormat")))
}

#[cfg(not(windows))]
fn cred_read_checked(target: &str)->std::io::Result<Option<String>> {
    // -w prints non-ASCII/control bytes as unmarked hex. -g has an explicit
    // 0x prefix, so Korean passwords and literal hex strings remain distinct.
    let mut o=security(&["find-generic-password","-s",KEYCHAIN_SERVICE,"-a",target,"-g"]).ok_or_else(||std::io::Error::other(tr!("store.keychainOpen")))?;
    let result=if o.status.success(){security_password(&String::from_utf8_lossy(&o.stderr)).map(Some)}
        // errSecItemNotFound (-25300), returned as an eight-bit process status.
        else if o.status.code()==Some(44){Ok(None)}
        else {Err(std::io::Error::other(tr!("store.keychainRead")))};
    use zeroize::Zeroize;o.stdout.zeroize();o.stderr.zeroize();result
}

fn cred_read(target:&str)->Option<String> {cred_read_checked(target).ok().flatten()}

#[cfg(not(windows))]
fn cred_delete(target: &str) {
    let _ = security(&["delete-generic-password", "-s", KEYCHAIN_SERVICE, "-a", target]);
}

#[cfg(not(windows))]
fn security_arg(value:&str)->String {
    format!("\"{}\"",value.replace('\\',"\\\\").replace('"',"\\\""))
}

#[cfg(not(windows))]
fn cred_write(target: &str, pass: &str) {
    if let Err(e) = cred_write_checked(target, pass) {
        crate::log!("keychain write {target}: {e}");
    }
}

/// Hand the item to `security`; Err when it can't even be attempted. Whether the Keychain took
/// it is only known by reading it back ([`set_password_checked`]).
#[cfg(not(windows))]
fn cred_write_checked(target: &str, pass: &str) -> std::io::Result<()> {
    use std::io::Write;
    // The secret goes through stdin (`security -i`), hex-encoded (-X), so it never shows up
    // in the process list. -U updates an existing item.
    let hex=zeroize::Zeroizing::new(pass.bytes().map(|b|format!("{b:02x}")).collect::<String>());
    if target.chars().any(char::is_control) { return Err(std::io::Error::other(tr!("store.controlChar"))); }
    let line=zeroize::Zeroizing::new(format!("add-generic-password -U -s {KEYCHAIN_SERVICE} -a {} -l {} -X \"{}\"\n",security_arg(target),security_arg(&format!("Itda ({target})")),hex.as_str()));
    // Apple's interactive parser has a 4096-byte line buffer. Never let a
    // truncated line replace a valid stored password with partial bytes.
    if line.len()>=4096 {return Err(std::io::Error::other(tr!("store.tooLong")));}
    let child = std::process::Command::new("/usr/bin/security")
        .arg("-i")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn();
    let mut c = child.map_err(|_| std::io::Error::other(tr!("store.keychainOpen")))?;
    let wrote = c.stdin.take().map(|mut i| i.write_all(line.as_bytes()));
    let status = c.wait()?;
    match wrote {
        Some(Ok(())) if status.success() => Ok(()),
        _ => Err(std::io::Error::other(tr!("store.keychainSave"))),
    }
}

/// Hand Remote Desktop its sign-in (the same TERMSRV/<host> entry mstsc's "remember me" makes).
#[cfg(windows)]
pub fn set_rdp_cred(host: &str, user: &str, pass: &str) {
    let target = w(&format!("TERMSRV/{host}"));
    let mut blob: Vec<u16> = pass.encode_utf16().collect();
    let mut u = w(user);
    unsafe {
        let mut cred: CREDENTIALW = std::mem::zeroed();
        cred.Type = CRED_TYPE_DOMAIN_PASSWORD;
        cred.TargetName = target.as_ptr() as *mut u16;
        cred.CredentialBlobSize = (blob.len() * 2) as u32;
        cred.CredentialBlob = blob.as_mut_ptr() as *mut u8;
        cred.Persist = CRED_PERSIST_LOCAL_MACHINE;
        cred.UserName = u.as_mut_ptr();
        CredWriteW(&cred, 0);
    }
}

/// Password viewers use to see this PC (VNC uses at most 8 characters), created on first use.
#[cfg(windows)]
pub fn share_password(set: Option<&str>, reset: bool) -> String {
    let key = if std::env::var_os("ITDA_TEST_HTTP").is_some() { "share-pw-test" } else { "share-pw" };
    if let Some(p) = set {
        let p: String = p.chars().take(8).collect();
        set_password(key, Some(&p));
        return p;
    }
    if !reset {
        if let Some(p) = cred_read(&target(key)) {
            return p;
        }
    }
    // No look-alikes (0/O, 1/l/I) so it can be read out and typed on a phone.
    const A: &[u8] = b"abcdefghjkmnpqrstuvwxyz23456789";
    let mut b = [0u8; 8];
    let _ = getrandom::getrandom(&mut b);
    let p: String = b.iter().map(|x| A[*x as usize % A.len()] as char).collect();
    set_password(key, Some(&p));
    p
}

// Test runs keep their own web credentials so they never touch the real ones.
fn web_credential_id(pin: bool) -> &'static str {
    match (pin, std::env::var_os("ITDA_TEST_HTTP").is_some()) {
        (true, false) => "web-pin",
        (true, true) => "web-pin-test",
        (false, false) => "web-device-key",
        (false, true) => "web-device-key-test",
    }
}

fn make_web_pin() -> std::io::Result<String> {
    let mut bytes = [0u8; 4];
    // Rejection sampling keeps all six-digit PINs equally likely.
    loop {
        getrandom::getrandom(&mut bytes).map_err(std::io::Error::other)?;
        let n = u32::from_le_bytes(bytes);
        if n < u32::MAX / 1_000_000 * 1_000_000 {
            return Ok(format!("{:06}", n % 1_000_000));
        }
    }
}

pub fn web_pin() -> std::io::Result<zeroize::Zeroizing<String>> {
    let saved = get_password_checked(web_credential_id(true))?;
    web_pin_or_create(saved, set_password_checked)
}

fn web_pin_or_create(
    saved: Option<String>,
    write: impl FnMut(&str, Option<&str>) -> std::io::Result<()>,
) -> std::io::Result<zeroize::Zeroizing<String>> {
    if let Some(pin) = saved.map(zeroize::Zeroizing::new) {
        if pin.len() == 6 && pin.bytes().all(|b| b.is_ascii_digit()) {
            return Ok(pin);
        }
    }
    let pin = zeroize::Zeroizing::new(make_web_pin()?);
    write_new_web_pin(&pin, write)?;
    Ok(pin)
}

fn write_new_web_pin(
    pin: &str,
    mut write: impl FnMut(&str, Option<&str>) -> std::io::Result<()>,
) -> std::io::Result<()> {
    // Never publish a new PIN while cookies signed by the previous key still work.
    write(web_credential_id(false), Some(&make_web_device_key()?))?;
    write(web_credential_id(true), Some(pin))
}

fn make_web_device_key() -> std::io::Result<zeroize::Zeroizing<String>> {
    let mut bytes = zeroize::Zeroizing::new([0u8; 32]);
    getrandom::getrandom(&mut *bytes).map_err(std::io::Error::other)?;
    Ok(zeroize::Zeroizing::new(bytes.iter().map(|b| format!("{b:02x}")).collect()))
}

pub fn web_device_key() -> std::io::Result<zeroize::Zeroizing<String>> {
    let id = web_credential_id(false);
    if let Some(key) = get_password_checked(id)?.map(zeroize::Zeroizing::new) {
        if key.len() == 64 && key.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Ok(key);
        }
    }
    let key = make_web_device_key()?;
    set_password_checked(id, Some(&key))?;
    Ok(key)
}

pub fn reset_web_pin() -> std::io::Result<()> {
    let old = get_password_checked(web_credential_id(true))?.map(zeroize::Zeroizing::new);
    let mut pin = zeroize::Zeroizing::new(make_web_pin()?);
    while old.as_ref().is_some_and(|old| **old == *pin) {
        pin = zeroize::Zeroizing::new(make_web_pin()?);
    }
    write_new_web_pin(&pin, set_password_checked)
}

pub fn get_password(id: &str) -> Option<String> {
    cred_read(&target(id)).or_else(|| {
        // Saved under the old app name: move it.
        let old = format!("mvnc/{id}");
        let p = cred_read(&old)?;
        set_password(id, Some(&p));
        cred_delete(&old);
        Some(p)
    })
}

/// Store (Some) or delete (None) the saved password of host `id`.
pub fn set_password(id: &str, pass: Option<&str>) {
    let t = target(id);
    match pass {
        Some(p) => cred_write(&t, p),
        None => cred_delete(&t),
    }
}

/// A locked/inaccessible vault must not be treated as an absent rollback value.
pub fn get_password_checked(id:&str)->std::io::Result<Option<String>> {
    match cred_read_checked(&target(id))? {
        Some(value)=>Ok(Some(value)),
        None=>cred_read_checked(&format!("mvnc/{id}")),
    }
}

/// Configuration provisioning must not report success when the OS vault rejected a write.
pub fn set_password_checked(id: &str, pass: Option<&str>) -> std::io::Result<()> {
    if id.chars().any(char::is_control) {return Err(std::io::Error::other(tr!("store.controlChar")));}
    #[cfg(not(windows))]
    if pass.is_some_and(|p|p.len().saturating_mul(2)+format!("add-generic-password -U -s {KEYCHAIN_SERVICE} -a {} -l {} -X \"\"\n",security_arg(&target(id)),security_arg(&format!("Itda ({})",target(id)))).len()>=4096) {
        return Err(std::io::Error::other(tr!("store.tooLong")));
    }
    match pass {
        Some(p) => cred_write_checked(&target(id), p)?,
        None => {
            cred_delete(&target(id));
            cred_delete(&format!("mvnc/{id}"));
        }
    }
    let mut got = if pass.is_some() { cred_read_checked(&target(id))? } else { get_password_checked(id)? };
    let ok=got.as_deref()==pass;
    if let Some(value)=got.as_mut() {use zeroize::Zeroize;value.zeroize();}
    if ok {
        Ok(())
    } else {
        #[cfg(not(windows))]
        let message=tr!("store.keychainSave");
        #[cfg(windows)]
        let message=tr!("store.winSave");
        Err(std::io::Error::other(message))
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn missing_or_invalid_web_pin_replaces_signing_key_before_saving_pin() {
        for stored in [None, Some("invalid".to_owned())] {
            let mut written = Vec::new();
            let pin = super::web_pin_or_create(stored, |id, value| {
                written.push((id.to_owned(), value.unwrap().to_owned()));
                Ok(())
            }).unwrap();
            assert_eq!(written.len(), 2);
            assert_eq!(written[0].0, super::web_credential_id(false));
            assert_eq!(written[0].1.len(), 64);
            assert!(written[0].1.bytes().all(|b| b.is_ascii_hexdigit()));
            assert_eq!(written[1], (super::web_credential_id(true).into(), pin.to_string()));
            assert_eq!(pin.len(), 6);
            assert!(pin.bytes().all(|b| b.is_ascii_digit()));
        }
        let pin = super::web_pin_or_create(Some("012345".into()), |_, _| panic!("valid PIN must not rotate the key")).unwrap();
        assert_eq!(pin.as_str(), "012345");

        let result = super::web_pin_or_create(None, |id, _| {
            assert_eq!(id, super::web_credential_id(false), "must not save a PIN after key rotation fails");
            Err(std::io::Error::other("test vault rejected the signing key"))
        });
        assert!(result.is_err());
    }

    use super::*;

    #[test]
    fn a_refused_save_names_itdas_own_folder() {
        #[cfg(windows)]
        let refused = [2, 3, 5, 32, 33];
        #[cfg(not(windows))]
        let refused = [1, 2, 13, 20];
        for code in refused {
            let text = save_error_text(&std::io::Error::from_raw_os_error(code));
            assert!(text.contains("Itda") && text.contains(if cfg!(windows) { "%APPDATA%" } else { "Application Support" }), "{code}: {text}");
        }
        // A full disk, and what was written for the screen, read the same everywhere.
        let full = std::io::Error::from_raw_os_error(if cfg!(windows) { 112 } else { 28 });
        assert_eq!(save_error_text(&full), tr!("fx.local.full").to_string());
        assert_eq!(save_error_text(&std::io::Error::other("said already")), "said already");
    }

    /// The real thing: a file sits where the folder should be.
    #[test]
    fn a_save_that_really_fails_is_explained() {
        let base = std::env::temp_dir().join(format!("itda-save-refused-{}", new_id()));
        std::fs::write(&base, b"x").unwrap();
        let e = write_atomic_in(&base.join("Itda"), "settings.json", b"{}").unwrap_err();
        std::fs::remove_file(&base).unwrap();
        let text = save_error_text(&e);
        assert!(!text.contains("os error") && text.contains("Itda"), "{e:?}: {text}");
    }


    #[test]
    fn a_mac_saved_twice_uses_the_high_performance_one() {
        let mk = |id: &str, host: &str, lan: &str, hp: bool| Host { id: id.into(), host: host.into(), lan: lan.into(), hp: Hp { on: hp, port: 5910, ..Default::default() }, ..Default::default() };
        let tail = mk("a", "jiun-mini.example.ts.net", "192.168.32.55", true);
        let lan = mk("b", "192.168.32.55", "192.168.32.55", false);
        let other = mk("c", "192.168.32.77", "", false);
        let alt_port = mk("d", "192.168.32.55:5901", "", false);
        let mut pc = mk("e", "192.168.32.55", "", false);
        pc.os = "windows".into();
        let hosts = vec![tail.clone(), lan.clone(), other.clone(), alt_port.clone(), pc.clone()];
        assert_eq!(tail.hp_route(&hosts).map(|h| &h.id[..]), Some("a"), "its own");
        assert_eq!(lan.hp_route(&hosts).map(|h| &h.id[..]), Some("a"), "the same Mac by its LAN address");
        assert!(other.hp_route(&hosts).is_none(), "another Mac");
        assert!(alt_port.hp_route(&hosts).is_none(), "another server on that address");
        assert!(pc.hp_route(&hosts).is_none(), "not a Mac");
    }

    #[test]
    fn nearby_trust_is_off_for_new_installs_and_kept_for_old_ones() {
        assert!(!super::Settings::default().share.trust_near);
        let old: super::Settings = serde_json::from_str(r#"{"share":{"on":true,"port":5900,"ask":true,"trust_near":true}}"#).unwrap();
        assert!(old.share.trust_near, "a saved choice must survive the new default");
    }

    #[test]
    fn files_only_devices_are_reached_over_ssh() {
        let mut h = super::Host { host: "nas.local".into(), kind: "files".into(), os: "linux".into(), ..Default::default() };
        assert!(h.is_files() && !h.is_rdp());
        assert_eq!(crate::files::ssh_endpoint(&h), ("nas.local".into(), 22));
        h.ssh.port = 2200;
        assert_eq!(crate::files::ssh_endpoint(&h), ("nas.local".into(), 2200));
        // A port written with the address is the SSH port here (not VNC's).
        h.host = "nas.local:2222".into();
        h.lan = "192.168.0.30".into();
        assert_eq!(crate::files::ssh_endpoint(&h), ("nas.local".into(), 2222));
        h.files.port = 2022;
        assert_eq!(h.files_port(), 2022);
        // Precedence: the files' own port, the address's, the SSH setting's, then 22.
        h.files.port = 0;
        assert_eq!(h.files_port(), 2222, "a port written with the address was lost");
        h.host = "nas.local".into();
        assert_eq!(h.files_port(), 2200);
        h.ssh.port = 0;
        assert_eq!(h.files_port(), 22);
        // An unbracketed IPv6 address has no port; a bracketed one keeps it.
        for (addr, port) in [("2001:db8::1", 22), ("2001:db8:1::0", 22), ("fe80::", 22), ("[2001:db8::1]:2222", 2222), ("[2001:db8::1]", 22)] {
            h.host = addr.into();
            assert_eq!(h.files_port(), port, "{addr}");
        }
        h.host = "nas.local:2222".into();
        h.files.port = 2022;
        // Not a Mac: never routed through high-performance sharing.
        assert!(h.hp_route(std::slice::from_ref(&h)).is_none());
        // Kept as written by versions that don't know it.
        let back: super::Host = serde_json::from_str(&serde_json::to_string(&h).unwrap()).unwrap();
        assert!(back.is_files());
    }

    #[test]
    fn lan_address_keeps_the_port_and_the_way_in() {
        let mut h = super::Host { host: "jiun-home.tail.ts.net".into(), lan: "192.168.32.32".into(), kind: "rdp".into(), ..Default::default() };
        assert_eq!(h.at_lan().host, "192.168.32.32");
        h.host = "jiun-home.tail.ts.net:3390".into();
        assert_eq!(h.at_lan().host, "192.168.32.32:3390");
        h.kind = String::new();
        h.ssh.on = true;
        assert_eq!(h.probe_addr("192.168.32.32:5901"), "192.168.32.32:22");
        // At the LAN address it must prove to be the device named by its own address.
        assert_eq!(h.at_lan().key_alias, "jiun-home.tail.ts.net");
        // Without a LAN address nothing is probed or changed.
        h.lan.clear();
        assert!(!h.lan_fallback());
        assert_eq!(h.reachable().host, h.host);
        // Plain VNC can't check who answers: never sent to the LAN address.
        h.lan = "192.168.32.32".into();
        h.ssh.on = false;
        assert!(!h.lan_fallback());
        // RDP only with a server key seen at its own address.
        h.kind = "rdp".into();
        h.id = "lan-test-no-key".into();
        assert!(!h.lan_fallback());
        h.ssh.on = true;
        h.kind = String::new();
        assert_eq!(h.lan_fallback(), cfg!(target_os = "macos"));
    }

    #[test]
    fn rdp_probe_uses_the_connection_endpoint_for_ipv6() {
        let mut host = super::Host {
            host: "workstation.example".into(),
            lan: "::1".into(),
            kind: "rdp".into(),
            ..Default::default()
        };
        let listener = std::net::TcpListener::bind("[::1]:0").unwrap();
        let endpoint = listener.local_addr().unwrap();
        host.host = format!("workstation.example:{}", endpoint.port());
        let lan = host.at_lan();
        assert_eq!(lan.key_alias, "workstation.example");
        assert_eq!(lan.host, endpoint.to_string());
        assert!(lan.answers_at(&lan.host));
        #[cfg(target_os = "macos")]
        assert!(lan.answers_at(&format!("[::1%lo0]:{}", endpoint.port())));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn hp_routes_to_lan_using_the_inherited_ssh_port() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let mut host = super::Host {
            host: "invalid.invalid".into(),
            lan: "127.0.0.1".into(),
            hp: super::Hp { on: true, ..Default::default() },
            ..Default::default()
        };
        host.files.port = port;
        assert_eq!(host.probe_addr("127.0.0.1"), format!("127.0.0.1:{port}"));
        let route = host.reachable();
        assert_eq!(route.host, "127.0.0.1");
        assert_eq!(route.key_alias, host.host);
        let login = super::resolve(&host, &[]);
        let ssh = crate::hp_upgrade::ssh_cfg_with(&route, &login, String::new());
        assert_eq!(ssh.port, port);
        assert_eq!(ssh.key_alias, host.host);
        host.ssh.port = 2222;
        assert_eq!(host.probe_addr("127.0.0.1"), "127.0.0.1:2222");
        host.files.host = "separate.invalid".into();
        host.ssh.port = 0;
        assert_eq!(host.probe_addr("127.0.0.1"), "127.0.0.1:22");
    }

    #[cfg(not(windows))]
    #[test]
    fn keychain_password_format_preserves_unicode_quotes_and_literal_hex() {
        assert_eq!(super::security_password("password: \"70617373\"\n").unwrap(),"70617373");
        assert_eq!(super::security_password("password: \"a\"b\"\n").unwrap(),"a\"b");
        assert_eq!(super::security_password("password: \n").unwrap(),"");
        let value="한글\\line\n끝";
        let hex:String=value.bytes().map(|b|format!("{b:02X}")).collect();
        assert_eq!(super::security_password(&format!("password: 0x{hex}  \"escaped hint\"\n")).unwrap(),value);
        assert!(super::security_password("password: 0xZZ\n").is_err());
        assert_eq!(super::security_arg("a\\b\"c"),"\"a\\\\b\\\"c\"");
    }
    #[test]
    fn groups_from_old_comma_field() {
        let mut h = super::Host { group: " 집, 회사,,집 ".into(), ..Default::default() };
        h.normalize_groups();
        assert_eq!(h.groups, ["집", "회사"]);
        assert_eq!(h.group, "집, 회사");
        h.groups = vec![];
        h.group = String::new();
        h.normalize_groups();
        assert!(h.groups.is_empty() && h.group.is_empty());
        let mut h = super::Host { group: "old".into(), groups: vec!["A".into(), "a".into(), " B ".into()], ..Default::default() };
        h.normalize_groups();
        assert_eq!((h.groups.clone(), h.group.as_str()), (vec!["A".to_string(), "B".to_string()], "A, B"));
    }

    // (Keychain access needs the user's GUI login session, so this only runs on Windows.)
    #[cfg(windows)]
    #[test]
    fn credential_roundtrip() {
        let id = "test-0000";
        set_password(id, Some("p@ss 한글 ✓"));
        assert_eq!(get_password(id).as_deref(), Some("p@ss 한글 ✓"));
        set_password(id, None);
        assert_eq!(get_password(id), None);
    }

    #[cfg(windows)]
    #[test]
    fn legacy_credential_moves() {
        let id = "test-0001";
        let old = format!("mvnc/{id}");
        set_password(id, None);
        // Write an entry under the pre-rename target, as 0.2 did.
        unsafe {
            let t = w(&old);
            let mut blob: Vec<u16> = "old pw".encode_utf16().collect();
            let mut cred: CREDENTIALW = std::mem::zeroed();
            cred.Type = CRED_TYPE_GENERIC;
            cred.TargetName = t.as_ptr() as *mut u16;
            cred.CredentialBlobSize = (blob.len() * 2) as u32;
            cred.CredentialBlob = blob.as_mut_ptr() as *mut u8;
            cred.Persist = CRED_PERSIST_LOCAL_MACHINE;
            CredWriteW(&cred, 0);
        }
        assert_eq!(get_password(id).as_deref(), Some("old pw"));
        assert_eq!(cred_read(&old), None, "old entry removed");
        assert_eq!(cred_read(&target(id)).as_deref(), Some("old pw"));
        set_password(id, None);
    }

    #[test]
    fn a_failed_write_keeps_the_previous_file_and_says_so() {
        let d = std::env::temp_dir().join(format!("itda-store-test-{}", new_id()));
        std::fs::create_dir_all(&d).unwrap();
        write_atomic_in(&d, "hosts.json", b"[1]").unwrap();
        assert_eq!(std::fs::read(d.join("hosts.json")).unwrap(), b"[1]");
        // A failed rename removes only its temporary file and leaves the prior data alone.
        let blocked = d.join("blocked.json");
        std::fs::create_dir(&blocked).unwrap();
        std::fs::write(blocked.join("original"), b"[1]").unwrap();
        assert!(write_atomic_in(&d, "blocked.json", b"[2]").is_err());
        assert_eq!(std::fs::read(blocked.join("original")).unwrap(), b"[1]");
        assert_eq!(std::fs::read_dir(&d).unwrap().count(), 2);
        // So does a folder that can't be created.
        assert!(write_atomic_in(&d.join("hosts.json").join("x"), "a.json", b"{}").is_err());
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn host_json_defaults() {
        let h: Host = serde_json::from_str(r#"{"id":"a","host":"mac.local"}"#).unwrap();
        assert!(h.opts.clipboard && h.opts.reconnect && !h.opts.swap);
        assert_eq!(h.label(), "mac.local");
    }
}
