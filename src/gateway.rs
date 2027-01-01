//! Web viewer gateway. Other devices (phones, tablets, Macs, Linux, any browser) open
//! http://<this PC>:<port>/, sign in with the access PIN and pick a device from the address
//! book (or this PC itself). The gateway logs in to the device with the saved password (over
//! SSH when the connection uses it; RDP is translated to RFB here), then hands the browser a
//! plain RFB stream over a WebSocket, so passwords never reach the browser. The browser can
//! also manage the address book and accounts. On macOS a second, local listener (127.0.0.1,
//! signed in with a token instead of a PIN) serves the app's own connection windows.

use crate::prelogin::{Gate, Place};
use crate::rfb::{self, Creds};
use crate::store;
use crate::tunnel::{self, SshCfg, Tunnel};
use crate::ws;
use serde_json::json;
use std::collections::HashMap;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{IpAddr, Ipv4Addr, Shutdown, SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering::Relaxed};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

mod known;
mod pin;

const INDEX: &str = include_str!("../web/viewer/index.html");
const CSS: &str = include_str!("../web/viewer/viewer.css");
const JS: &str = include_str!("../web/viewer/viewer.js");
const INTERACTION: &str = include_str!("../web/viewer/interaction.js");
const MONITORS: &str = include_str!("../web/viewer/monitors.js");
const NOVNC: &str = include_str!("../web/viewer/novnc.min.js");
const ICON: &str = include_str!("../assets/itda.svg");
const ICON_PNG: &[u8] = include_bytes!("../assets/itda-192.png");
const MANIFEST: &str = include_str!("../web/viewer/manifest.webmanifest");
const ICON_PNG_512: &[u8] = include_bytes!("../assets/itda-512.png");
const SW: &str = include_str!("../web/viewer/sw.js");

const SESSION_TTL: Duration = Duration::from_secs(12 * 3600);

struct WebCredentials {
    pin: zeroize::Zeroizing<String>,
    known_devices: Option<known::Devices>,
}

struct Running {
    port: u16,
    policy: Arc<store::Web>,
    credentials: Arc<WebCredentials>,
    stop: Arc<AtomicBool>,
    /// The accept loop; joined on stop so the port is free again right away.
    thread: std::thread::JoinHandle<()>,
}

/// The web viewer for other devices (0.0.0.0, PIN).
static RUNNING: Mutex<Option<Running>> = Mutex::new(None);
struct SessionToken {
    value: String,
    issued: Instant,
    local: bool,
    secure: bool,
    /// What the Sharing page shows about it (never the token): a public id to sign it out
    /// by, where it signed in from, a coarse browser name, and the wall-clock times.
    id: String,
    source: String,
    agent: String,
    /// It signed in as a returning browser (a valid known-device cookie).
    known: bool,
    /// The id the known-device cookie it holds now carries (renewed or new at sign-in).
    device: Option<known::Id>,
    signed_in: u64,
    last_seen: u64,
}
impl SessionToken {
    /// Still signs requests in: a browser's for its 12 hours, the app's own windows for as long
    /// as the app runs (a window left open overnight must be able to connect again).
    fn fresh(&self) -> bool {
        self.local || self.issued.elapsed() < SESSION_TTL
    }
}
/// Sessions, with one rule for every change: TOKENS is taken first (then LIVE or
/// REVOKED_DEVICES), so signing in, registering a viewer and signing out see one order.
static TOKENS: Mutex<Vec<SessionToken>> = Mutex::new(Vec::new());
/// Drop expired sessions, except those whose viewers are still open: they stay listed
/// (and can be signed out) until those close. They no longer sign anything in.
fn prune(tokens: &mut Vec<SessionToken>, live: &[(u64, String, TcpStream)]) {
    tokens.retain(|t| t.fresh() || live.iter().any(|(_, session, _)| *session == t.id));
}
/// Browsers signed out from the Sharing page: their known-device cookie is no longer
/// recognized (they sign in as a new browser and get a new one). Kept for this process.
static REVOKED_DEVICES: Mutex<Vec<known::Id>> = Mutex::new(Vec::new());
/// Called when the signed-in browsers change (sign-in, sign-out), so the Sharing page can
/// show them.
pub static ON_SESSIONS: OnceLock<fn()> = OnceLock::new();
fn sessions_changed() {
    if let Some(f) = ON_SESSIONS.get() {
        f();
    }
}
fn wall_now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs())
}
// Survives viewer restarts and settings changes within the process.
static PIN_LIMITER: Mutex<Option<pin::Limiter>> = Mutex::new(None);

/// Open browser sessions of the web viewer, closed when it stops.
/// Each entry leaves with its connection (`LiveConn`), so remote viewers don't pile up sockets.
/// (ticket, the session it belongs to, the socket): signing a browser out closes its own.
static LIVE: Mutex<Vec<(u64, String, TcpStream)>> = Mutex::new(Vec::new());
struct LiveConn(u64);
impl LiveConn {
    /// Register a remote viewer's socket under its session. The session is checked again
    /// under the lock `revoke` holds, so a viewer that passed its check just before its
    /// browser was signed out can't slip in afterwards. (Lock order: TOKENS, then LIVE.)
    fn track(c: &TcpStream, stop: &AtomicBool) -> io::Result<Self> {
        let session = SESSION.with(|s| s.borrow().clone());
        let tokens = TOKENS.lock().unwrap();
        if !tokens.iter().any(|t| !t.local && t.id == session && t.fresh()) {
            return Err(io::Error::from(io::ErrorKind::PermissionDenied));
        }
        let mut live = LIVE.lock().unwrap();
        if stop.load(Relaxed) {
            return Err(io::Error::from(io::ErrorKind::Interrupted));
        }
        let ticket = LOCAL_STREAM_ID.fetch_add(1, Relaxed);
        live.push((ticket, session, c.try_clone()?));
        Ok(Self(ticket))
    }
}
impl Drop for LiveConn {
    fn drop(&mut self) {
        LIVE.lock().unwrap().retain(|(ticket, _, _)| *ticket != self.0);
    }
}
/// The connection attempts (?attempt=, a random token of the page's own) browsers have open
/// here. A browser isn't told that its link died quietly: the page asks (/api/me?attempt=).
static VIEWING: Mutex<Vec<(u64, String)>> = Mutex::new(Vec::new());
struct Viewing(u64);
impl Viewing {
    fn track(attempt: &str) -> Self {
        let ticket = LOCAL_STREAM_ID.fetch_add(1, Relaxed);
        VIEWING.lock().unwrap().push((ticket, attempt.into()));
        Self(ticket)
    }
}
impl Drop for Viewing {
    fn drop(&mut self) {
        VIEWING.lock().unwrap().retain(|(ticket, _)| *ticket != self.0);
    }
}
/// Whether that attempt's connection is still open here (the app's own windows, by way of the app).
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub fn attempt_open(attempt: &str) -> bool {
    VIEWING.lock().unwrap().iter().any(|(_, x)| x == attempt)
}
/// The attempt named in a request, if it could be one.
fn attempt_of(query: &str) -> Option<String> {
    let a: String = query.split('&').find_map(|kv| kv.strip_prefix("attempt="))?.chars().filter(|c| c.is_ascii_alphanumeric() || *c == '-').take(64).collect();
    (!a.is_empty()).then_some(a)
}
// Native monitor views share a relay; closing the final view must stop both sockets,
// without waiting for WebKit to collect cross-window JavaScript references.
static LOCAL_STREAMS: Mutex<Vec<(u64, String, TcpStream, TcpStream)>> = Mutex::new(Vec::new());
static LOCAL_STREAM_ID: AtomicU64 = AtomicU64::new(1);
struct LocalRelay(u64);
impl LocalRelay {
    fn track(id: &str, client: &TcpStream, remote: &TcpStream) -> io::Result<Self> {
        let ticket=LOCAL_STREAM_ID.fetch_add(1,Relaxed);
        LOCAL_STREAMS.lock().unwrap().push((ticket,id.into(),client.try_clone()?,remote.try_clone()?));
        Ok(Self(ticket))
    }
}
impl Drop for LocalRelay {
    fn drop(&mut self) { LOCAL_STREAMS.lock().unwrap().retain(|(ticket,_,_,_)| *ticket!=self.0); }
}
#[cfg_attr(windows, allow(dead_code))]
pub fn close_local(id: &str) {
    LOCAL_STREAMS.lock().unwrap().retain(|(_,owner,client,remote)| {
        if owner!=id {return true;}
        let _=client.shutdown(Shutdown::Both);let _=remote.shutdown(Shutdown::Both);false
    });
}

/// The local listener (the macOS app's connection windows): 127.0.0.1 only, signed in with
/// this token instead of a PIN. Runs beside the web viewer and is never stopped.
static LOCAL: Mutex<Option<(u16, String)>> = Mutex::new(None);

/// Passwords typed for one connection (not saved), for the app's own windows only.
static TYPED: Mutex<Vec<(String, String)>> = Mutex::new(Vec::new());

pub fn running() -> Option<u16> {
    RUNNING.lock().unwrap().as_ref().map(|r| r.port)
}

pub fn access_pin() -> String {
    RUNNING.lock().unwrap().as_ref().map_or_else(String::new, |running| running.credentials.pin.as_str().to_owned())
}
/// Why a port couldn't be opened, for the Sharing page.
pub fn port_error(port: u16, e: io::Error) -> io::Error {
    crate::log!("port {port}: {e}");
    let text = match e.kind() {
        io::ErrorKind::AddrInUse => tr!("pcshare.portInUse", port = port),
        // (Windows sets ranges of ports aside; elsewhere the low ones need an administrator.)
        io::ErrorKind::PermissionDenied => tr!("pcshare.portReserved", port = port),
        _ => tr!("pcshare.portBusy", port = port, error = e),
    };
    io::Error::new(e.kind(), text)
}

/// Start (or restart on a new port). Errors are for the person: port busy etc.
pub fn start(policy: &store::Web) -> io::Result<()> {
    if RUNNING.lock().unwrap().as_ref().is_some_and(|running| running.policy.as_ref() == policy) {
        return Ok(());
    }
    stop();
    let port = policy.port;
    let l = TcpListener::bind(("0.0.0.0", port)).map_err(|e| port_error(port, e))?;
    let port = l.local_addr()?.port(); // the real one, also when asked for 0
    let stop = Arc::new(AtomicBool::new(false));
    let policy = Arc::new(policy.clone());
    // Vault I/O happens once when opening the listener, never in a request or the limiter.
    let pin = store::web_pin()?;
    let known_devices = match store::web_device_key() {
        Ok(key) => Some(known::Devices::new(key.as_bytes())),
        Err(e) => {
            crate::log!("web: returning-browser cookies unavailable: {e}");
            None
        }
    };
    let credentials = Arc::new(WebCredentials { pin, known_devices });
    let thread = serve(l, Some(policy.clone()), Some(credentials.clone()), stop.clone(), Some(Gate::new(MAX_UNSIGNED, MAX_CONNECTIONS)))?;
    crate::log!("web viewer on port {port}");
    *RUNNING.lock().unwrap() = Some(Running { port, policy, credentials, stop, thread });
    Ok(())
}

/// The URL that opens connection `id` in one of this machine's own windows, starting the
/// local listener (127.0.0.1, a free port) the first time.
#[cfg_attr(windows, allow(dead_code))]
pub fn local_url(id: &str) -> io::Result<String> {
    let mut g = LOCAL.lock().unwrap();
    if g.is_none() {
        let l = TcpListener::bind(("127.0.0.1", 0))?;
        let port = l.local_addr()?.port();
        serve(l, None, None, Arc::new(AtomicBool::new(false)), None)?;
        crate::log!("local viewer on port {port}");
        *g = Some((port, random_token()));
    }
    let (port, tok) = g.as_ref().unwrap();
    let id: String = id.chars().filter(|c| c.is_ascii_alphanumeric() || *c == '-').collect();
    // (ITDA_HP_TRACE: the viewer also times its own part of each frame.)
    let trace = if crate::trace::on() { "&trace=1" } else { "" };
    Ok(format!("http://127.0.0.1:{port}/auth?t={tok}&open={id}{trace}"))
}

/// Use this password (typed, not saved) for connection `id`; None forgets it.
pub fn set_typed(id: &str, pass: Option<String>) {
    let mut t = TYPED.lock().unwrap();
    t.retain(|(k, _)| k != id);
    if let Some(p) = pass {
        t.push((id.to_string(), p));
    }
}

pub(crate) fn typed(id: &str) -> Option<String> {
    TYPED.lock().unwrap().iter().find(|(k, _)| k == id).map(|(_, p)| p.clone())
}

fn random_token() -> String {
    let mut b = [0u8; 24];
    let _ = getrandom::getrandom(&mut b);
    b.iter().map(|x| format!("{x:02x}")).collect()
}

/// Open connections of one listener: the network's never use up the app's own windows'.
const MAX_CONNECTIONS: usize = 128;
/// Of those, how many one address may have before signing in. A page load takes about six at
/// a time, and several people can share an address (a router, a proxy on this computer).
const MAX_UNSIGNED: usize = 32;
struct Open(Arc<AtomicUsize>);
impl Open {
    fn enter(open: &Arc<AtomicUsize>) -> Option<Self> {
        let place = Self(open.clone());
        (open.fetch_add(1, Relaxed) < MAX_CONNECTIONS).then_some(place)
    }
}
impl Drop for Open {
    fn drop(&mut self) { self.0.fetch_sub(1, Relaxed); }
}
thread_local! {
    /// This connection's place among those not signed in, until its request proves otherwise.
    static UNSIGNED: std::cell::RefCell<Option<Place>> = const { std::cell::RefCell::new(None) };
}
/// A request line or header longer than this, or a head slower than REQUEST_TIME, ends the
/// connection (before anyone has signed in, so it must not hold memory or a thread for long).
const MAX_LINE: u64 = 8 << 10;
const REQUEST_TIME: Duration = Duration::from_secs(if cfg!(test) { 1 } else { 15 });
/// A browser that takes nothing of its answer for this long is gone (a WebSocket has its own).
const RESPONSE_STALL: Duration = Duration::from_secs(if cfg!(test) { 1 } else { 15 });
fn time_limits(c: &TcpStream) -> io::Result<()> {
    c.set_read_timeout(Some(Duration::from_secs(15)))?;
    c.set_write_timeout(Some(RESPONSE_STALL))
}

/// Blocking accept, so a new connection is served at once; `stop()` wakes it with a connect.
fn serve(
    l: TcpListener, policy: Option<Arc<store::Web>>, credentials: Option<Arc<WebCredentials>>,
    stop: Arc<AtomicBool>, gate: Option<Arc<Gate>>,
) -> io::Result<std::thread::JoinHandle<()>> {
    Ok(std::thread::spawn(move || {
        let open = Arc::new(AtomicUsize::new(0));
        while !stop.load(Relaxed) {
            match l.accept() {
                Ok(_) if stop.load(Relaxed) => break,
                Ok((c, peer)) => {
                    // Each connection has its own thread: past MAX_CONNECTIONS (viewer windows,
                    // file panes and page loads stay far below it) new ones are turned away.
                    let Some(place) = Open::enter(&open) else { continue };
                    let unsigned = match &gate {
                        Some(gate) => match gate.enter(peer.ip()) {
                            Some(place) => Some(place),
                            None => continue,
                        },
                        None => None,
                    };
                    // Small frames (cursor, one tile) must not wait for Nagle + delayed ACK.
                    let _ = c.set_nodelay(true);
                    crate::keepalive::watch(&c, crate::keepalive::VIEWER);
                    let policy = policy.clone();
                    let credentials = credentials.clone();
                    let stop = stop.clone();
                    // (No thread to be had ends this connection, not the app.)
                    let started = std::thread::Builder::new().spawn(move || {
                        let _place = place;
                        UNSIGNED.with(|u| *u.borrow_mut() = unsigned);
                        if let Err(e) = handle(c, peer, policy.as_deref(), credentials.as_deref(), &stop) {
                            crate::log!("web {peer}: {e}");
                        }
                        UNSIGNED.with(|u| u.borrow_mut().take());
                    });
                    if let Err(e) = started {
                        crate::log!("web {peer}: {e}");
                    }
                }
                Err(e) => {
                    crate::log!("web accept: {e}");
                    std::thread::sleep(Duration::from_millis(500));
                }
            }
        }
        crate::log!("web viewer stopped");
    }))
}

pub fn stop() {
    let r = RUNNING.lock().unwrap().take();
    if let Some(r) = r {
        r.stop.store(true, Relaxed);
        // Wake the blocked accept; if that fails the thread can't be joined, so leave it.
        match TcpStream::connect_timeout(&SocketAddr::from(([127, 0, 0, 1], r.port)), Duration::from_secs(1)) {
            Ok(_) => {
                let _ = r.thread.join();
            }
            Err(e) => crate::log!("web viewer stop: accept not woken: {e}"),
        }
    }
    for (_, _, s) in LIVE.lock().unwrap().drain(..) {
        let _ = s.shutdown(Shutdown::Both);
    }
    TOKENS.lock().unwrap().retain(|t| t.local);
}

/// The browsers signed in to the web viewer, for the Sharing page (no tokens).
pub fn sessions() -> serde_json::Value {
    let mut tokens = TOKENS.lock().unwrap();
    let live = LIVE.lock().unwrap();
    prune(&mut tokens, &live);
    serde_json::Value::Array(tokens.iter().filter(|t| !t.local).map(|t| json!({
        "id": t.id, "agent": t.agent, "source": t.source, "known": t.known, "expired": !t.fresh(),
        "signed_in": t.signed_in, "last_seen": t.last_seen,
        "viewing": live.iter().filter(|(_, session, _)| *session == t.id).count(),
    })).collect())
}

/// Sign browsers out (one by its public id, or every remote one): their session cookie and
/// known-device cookie stop working and their open viewers close. True when one matched.
pub fn revoke(id: Option<&str>) -> bool {
    let signed_out = {
        // One critical section: tokens, the revoked browser ids and the open viewers change
        // together, so a sign-in or a viewer registering can't land in between.
        let mut tokens = TOKENS.lock().unwrap();
        let live = LIVE.lock().unwrap();
        prune(&mut tokens, &live);
        let (gone, kept): (Vec<SessionToken>, Vec<SessionToken>) = std::mem::take(&mut *tokens).into_iter()
            .partition(|t| !t.local && id.is_none_or(|id| t.id == id));
        *tokens = kept;
        REVOKED_DEVICES.lock().unwrap().extend(gone.iter().filter_map(|t| t.device));
        // Viewers are found by their session id (LIVE holds only remote viewers).
        let targets = |session: &str| id.map_or(true, |id| session == id) || gone.iter().any(|t| t.id == session);
        let mut closed = 0;
        for (_, _, s) in live.iter().filter(|(_, session, _)| targets(session)) {
            let _ = s.shutdown(Shutdown::Both);
            closed += 1;
        }
        if gone.is_empty() && closed == 0 {
            return false;
        }
        gone.len().max(usize::from(closed > 0))
    };
    crate::log!("web: signed out {signed_out} browser(s) from the Sharing page");
    sessions_changed();
    true
}

/// A browser signing itself out: its session ends and so do the viewers it still has open
/// (another tab). Its known-device cookie stays: this isn't the owner turning it away.
fn sign_out(token: &str) {
    // (Tokens, then viewers, under one lock: see `LiveConn::track`.)
    let mut tokens = TOKENS.lock().unwrap();
    let Some(i) = tokens.iter().position(|t| t.value == token) else { return };
    let gone = tokens.remove(i);
    for (_, _, s) in LIVE.lock().unwrap().iter().filter(|(_, session, _)| *session == gone.id) {
        let _ = s.shutdown(Shutdown::Both);
    }
}

/// "iPhone · Safari": what kind of browser, from its User-Agent (nothing more specific).
fn coarse_agent(ua: &str) -> String {
    let device = if ua.contains("iPhone") { "iPhone" }
        else if ua.contains("iPad") { "iPad" }
        else if ua.contains("Android") { "Android" }
        else if ua.contains("Windows") { "Windows" }
        else if ua.contains("Mac OS X") || ua.contains("Macintosh") { "Mac" }
        else if ua.contains("CrOS") { "ChromeOS" }
        else if ua.contains("Linux") { "Linux" }
        else { "" };
    let browser = if ua.contains("SamsungBrowser") { "Samsung Internet" }
        else if ua.contains("Edg/") || ua.contains("EdgA/") || ua.contains("EdgiOS/") { "Edge" }
        else if ua.contains("Firefox/") || ua.contains("FxiOS/") { "Firefox" }
        else if ua.contains("Chrome/") || ua.contains("CriOS/") { "Chrome" }
        else if ua.contains("Safari/") { "Safari" }
        else { "" };
    [device, browser].into_iter().filter(|s| !s.is_empty()).collect::<Vec<_>>().join(" · ")
}

/// Addresses other devices can use: every LAN IPv4 (Tailscale's 100.x included).
pub fn urls(port: u16) -> Vec<Url> {
    let mut ips = local_ipv4();
    ips.retain(|ip| !ip.is_loopback() && !ip.is_link_local());
    ips.dedup();
    // Home Wi-Fi first (that is what the QR code encodes), Tailscale next; 172.16/12 is
    // usually a WSL/Hyper-V/Docker adapter that phones can't reach, so drop it when a
    // real LAN address exists.
    let rank = |ip: &Ipv4Addr| match ip.octets() {
        [192, 168, ..] => 0,
        [10, ..] => 1,
        [100, b, ..] if (64..128).contains(&b) => 2,
        [172, b, ..] if (16..32).contains(&b) => 4,
        _ => 3,
    };
    ips.sort_by_key(|ip| (rank(ip), ip.octets()));
    if ips.iter().any(|ip| rank(ip) < 2) {
        ips.retain(|ip| rank(ip) != 4);
    }
    ips.into_iter()
        .map(|ip| Url { url: format!("http://{ip}:{port}/"), kind: if rank(&ip) == 2 { "tailscale" } else { "lan" } })
        .collect()
}

#[cfg(windows)]
fn local_ipv4() -> Vec<Ipv4Addr> {
    use std::net::ToSocketAddrs;
    let host = std::env::var("COMPUTERNAME").unwrap_or_else(|_| "localhost".into());
    (host.as_str(), 0)
        .to_socket_addrs()
        .map(|it| it.filter_map(|a| if let SocketAddr::V4(a) = a { Some(*a.ip()) } else { None }).collect())
        .unwrap_or_default()
}

/// macOS: the interfaces' IPv4 addresses, as ifconfig lists them.
#[cfg(not(windows))]
fn local_ipv4() -> Vec<Ipv4Addr> {
    let out = std::process::Command::new("/sbin/ifconfig").output().map(|o| o.stdout).unwrap_or_default();
    String::from_utf8_lossy(&out)
        .lines()
        .filter_map(|l| l.trim().strip_prefix("inet ")?.split_whitespace().next()?.parse().ok())
        .collect()
}

#[derive(serde::Serialize)]
pub struct Url {
    pub url: String,
    /// "lan" | "tailscale"
    pub kind: &'static str,
}

// ---------------------------------------------------------------- HTTP

struct Req {
    method: String,
    path: String,
    query: String,
    headers: HashMap<String, String>,
    body: Vec<u8>,
}

/// Wait for more of the request, but never past `deadline` (each read gets only what is left,
/// so a client sending a byte at a time can't stretch it).
fn more(r: &mut BufReader<TcpStream>, deadline: Instant) -> io::Result<&[u8]> {
    let left = deadline.checked_duration_since(Instant::now()).filter(|d| !d.is_zero());
    let left = left.ok_or_else(|| io::Error::new(io::ErrorKind::TimedOut, "request too slow"))?;
    r.get_ref().set_read_timeout(Some(left))?;
    r.fill_buf()
}

/// One line of the request head, at most MAX_LINE long.
fn head_line(r: &mut BufReader<TcpStream>, deadline: Instant) -> io::Result<String> {
    let mut line = Vec::new();
    loop {
        let buf = more(r, deadline)?;
        if buf.is_empty() {
            break; // closed
        }
        let take = buf.iter().position(|&b| b == b'\n').map_or(buf.len(), |i| i + 1);
        line.extend_from_slice(&buf[..take]);
        r.consume(take);
        if line.len() as u64 > MAX_LINE {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "request line too long"));
        }
        if line.ends_with(b"\n") {
            break;
        }
    }
    Ok(String::from_utf8_lossy(&line).into_owned())
}

fn read_req(r: &mut BufReader<TcpStream>) -> io::Result<Req> {
    let started = Instant::now() + REQUEST_TIME;
    let line = head_line(r, started)?;
    let mut it = line.split_whitespace();
    let method = it.next().unwrap_or("").to_string();
    let target = it.next().unwrap_or("/");
    let (path, query) = target.split_once('?').unwrap_or((target, ""));
    let (path, query) = (path.to_string(), query.to_string());
    let mut headers = HashMap::new();
    let mut lines = 0;
    loop {
        let h = head_line(r, started)?;
        if h.is_empty() || h.trim().is_empty() {
            break;
        }
        if let Some((k, v)) = h.split_once(':') {
            headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
        }
        lines += 1;
        if lines > 64 {
            return Err(io::Error::other("too many headers"));
        }
    }
    let len: usize = headers.get("content-length").and_then(|v| v.parse().ok()).unwrap_or(0);
    let mut body = Vec::with_capacity(len.min(64 << 10));
    while body.len() < len.min(64 << 10) {
        let buf = more(r, started)?;
        if buf.is_empty() {
            return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "request body cut short"));
        }
        let take = buf.len().min(len.min(64 << 10) - body.len());
        body.extend_from_slice(&buf[..take]);
        r.consume(take);
    }
    // (Back to the per-read timeout for what follows, e.g. a WebSocket.)
    r.get_ref().set_read_timeout(Some(Duration::from_secs(15)))?;
    Ok(Req { method, path, query, headers, body })
}

fn respond(c: &mut TcpStream, status: &str, mime: &str, extra: &str, body: &[u8]) -> io::Result<()> {
    send(c, status, mime, "no-store", extra, body)
}

/// A built-in file: cached, but revalidated by its content hash, so an update shows at once
/// while an unchanged noVNC (189 KB) is a 304 instead of a fresh download per window.
fn asset(c: &mut impl Write, req: &Req, mime: &str, body: &'static [u8]) -> io::Result<()> {
    let etag = etag(body);
    let extra = format!("ETag: {etag}\r\n");
    if req.headers.get("if-none-match").is_some_and(|v| matches_etag(v, &etag)) {
        // The head a 200 would have, Content-Length included (RFC 9110 §8.6), and no body.
        return send_head(c, "304 Not Modified", mime, "no-cache", &extra, body.len(), b"");
    }
    send(c, "200 OK", mime, "no-cache", &extra, body)
}

/// The strong ETag of a built-in file: its FNV-1a hash, worked out once per file.
fn etag(body: &'static [u8]) -> String {
    static TAGS: Mutex<Vec<(usize, String)>> = Mutex::new(Vec::new());
    let mut tags = TAGS.lock().unwrap();
    let key = body.as_ptr() as usize;
    if let Some((_, t)) = tags.iter().find(|(k, _)| *k == key) {
        return t.clone();
    }
    let h = body.iter().fold(0xcbf2_9ce4_8422_2325u64, |h, &b| (h ^ b as u64).wrapping_mul(0x100_0000_01b3));
    let t = format!("\"{h:016x}\"");
    tags.push((key, t.clone()));
    t
}

/// If-None-Match: "*" or any listed tag, compared weakly (W/ prefixes ignored).
fn matches_etag(header: &str, etag: &str) -> bool {
    let bare = |t: &str| t.trim().trim_start_matches("W/").to_string();
    header.split(',').any(|t| t.trim() == "*" || bare(t) == bare(etag))
}

fn send(c: &mut impl Write, status: &str, mime: &str, cache: &str, extra: &str, body: &[u8]) -> io::Result<()> {
    send_head(c, status, mime, cache, extra, body.len(), body)
}

/// Head with Content-Length `len`, then `body` (empty for a 304's head-only answer).
fn send_head(c: &mut impl Write, status: &str, mime: &str, cache: &str, extra: &str, len: usize, body: &[u8]) -> io::Result<()> {
    // One write for the head: some clients read the status line in a single recv.
    let head = format!(
        "HTTP/1.1 {status}\r\nContent-Type: {mime}\r\nContent-Length: {len}\r\nCache-Control: {cache}\r\n\
         X-Content-Type-Options: nosniff\r\nX-Frame-Options: DENY\r\nReferrer-Policy: no-referrer\r\n\
         Content-Security-Policy: default-src 'self'; img-src 'self' data:; style-src 'self' 'unsafe-inline'; connect-src 'self' ws: wss:\r\n\
         {extra}Connection: close\r\n\r\n"
    );
    let mut out = head.into_bytes();
    out.extend_from_slice(body);
    c.write_all(&out)
}

fn json_resp(c: &mut TcpStream, status: &str, v: serde_json::Value) -> io::Result<()> {
    respond(c, status, "application/json; charset=utf-8", "", v.to_string().as_bytes())
}

/// An error for the web viewer, which may be in another language than this PC: `code` is the
/// message it shows in its own (`srv.*` in web/locales/, the same text as `gw.*` here), `error`
/// this PC's text for when it has no such message.
fn api_error(code: &str, text: &str) -> serde_json::Value {
    json!({"error": text, "code": code})
}

fn cookie_of<'a>(req: &'a Req, name: &str) -> Option<&'a str> {
    req.headers.get("cookie")?.split(';').find_map(|pair| {
        let (key, value) = pair.trim().split_once('=')?;
        (key == name).then_some(value)
    })
}

fn token_of(req: &Req) -> Option<&str> {
    cookie_of(req, "itda")
}

/// The session this request's cookie belongs to (its public id), if any.
fn session_of(req: &Req, local: bool, secure: bool) -> Option<String> {
    let t = token_of(req)?;
    let mut tokens = TOKENS.lock().unwrap();
    prune(&mut tokens, &LIVE.lock().unwrap());
    let token = tokens.iter_mut().find(|token| {
        token.fresh() && token.local == local && token.secure == secure && eq_ct(token.value.as_bytes(), t.as_bytes())
    })?;
    token.last_seen = wall_now();
    Some(token.id.clone())
}

fn authed(req: &Req, local: bool, secure: bool) -> bool {
    session_of(req, local, secure).is_some()
}

// The external listener only trusts TLS metadata supplied by a loopback proxy.
fn forwarded_https(req: &Req, peer: SocketAddr) -> bool {
    peer.ip().is_loopback() && req.headers.get("x-forwarded-proto").is_some_and(|p| p == "https")
}

/// Constant-time comparison (PINs and tokens).
fn eq_ct(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

/// Same-origin check for state-changing requests and the WebSocket (cross-site hijacking).
fn same_origin(req: &Req) -> bool {
    match (req.headers.get("origin"), req.headers.get("host")) {
        (Some(o), Some(h)) => o.strip_prefix("http://").or_else(|| o.strip_prefix("https://")) == Some(h.as_str()),
        (None, _) => true, // non-browser clients; still need the session cookie
        _ => false,
    }
}

/// Direct connections use the peer. Only a local proxy may assert a tailnet login
/// or forward an address, and its appended address is last in X-Forwarded-For.
fn source(req: &Req, peer: SocketAddr) -> pin::Source {
    if !peer.ip().is_loopback() {
        return peer.ip().into();
    }
    if let Some(login) = req.headers.get("tailscale-user-login").map(|s| s.trim()).filter(|s| !s.is_empty() && s.len() <= 256) {
        return pin::Source::Tailnet(login.to_string());
    }
    let forwarded = req.headers.get("x-forwarded-for").and_then(|v| v.rsplit(',').next()).and_then(|v| v.trim().parse::<IpAddr>().ok());
    forwarded.unwrap_or(peer.ip()).into()
}

fn login(c: &mut TcpStream, req: &Req, peer: SocketAddr, secure: bool, credentials: &WebCredentials, stop: &AtomicBool) -> io::Result<()> {
    let wall = SystemTime::now().duration_since(UNIX_EPOCH).ok().map(|d| d.as_secs());
    let signed_devices = credentials.known_devices.as_ref().zip(wall);
    // A browser signed out from the Sharing page isn't recognized by its old cookie.
    let known_id = signed_devices.and_then(|(key, now)| key.validate(cookie_of(req, known::COOKIE)?, now, secure))
        .filter(|id| !REVOKED_DEVICES.lock().unwrap().contains(id));
    let address = source(req, peer);
    let pin = serde_json::from_slice::<serde_json::Value>(&req.body).ok().and_then(|v| v["pin"].as_str().map(str::to_string)).unwrap_or_default();
    let decision = {
        let mut limiter = PIN_LIMITER.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if stop.load(Relaxed) {
            return Ok(());
        }
        let now = Instant::now();
        let limiter = limiter.get_or_insert_with(|| pin::Limiter::new(now));
        let verify = || eq_ct(pin.trim().as_bytes(), credentials.pin.as_bytes());
        match known_id {
            Some(id) => limiter.check_known(now, id, address.clone(), verify),
            None => limiter.check(now, address.clone(), verify),
        }
    };
    match decision {
        pin::Decision::Accepted => {}
        pin::Decision::Wrong { source_delay, budget_exhausted } => {
            if !source_delay.is_zero() {
                crate::log!("web: PIN attempts for one source paused for {} s", source_delay.as_secs());
            }
            if budget_exhausted {
                crate::log!("web: a PIN attempt budget is depleted; waiting for refill");
            }
            let mut body = api_error("srv.pinWrong", tr!("gw.pinWrong"));
            // This try started a pause: the page says so now, not after the next PIN is refused.
            if !source_delay.is_zero() {
                body["retry_after"] = json!(source_delay.as_secs());
            }
            return json_resp(c, "401 Unauthorized", body);
        }
        pin::Decision::RetryAfter(wait) => {
            let seconds = wait.as_secs() + u64::from(wait.subsec_nanos() != 0);
            let mut body = api_error("srv.pinLocked", tr!("gw.pinLocked"));
            body["retry_after"] = json!(seconds);
            return respond(c, "429 Too Many Requests", "application/json; charset=utf-8",
                &format!("Retry-After: {seconds}\r\n"), body.to_string().as_bytes());
        }
    }
    let shown = match &address {
        pin::Source::Tailnet(login) => login.clone(),
        pin::Source::Address(_) | pin::Source::Device(_) => source_ip(req, peer).to_string(),
    };
    let agent = coarse_agent(req.headers.get("user-agent").map_or("", String::as_str));
    let headers = issue_session(secure, Some(stop), shown, agent, known_id, signed_devices)?;
    sessions_changed();
    respond(c, "200 OK", "application/json; charset=utf-8", &headers, b"{\"ok\":true}")
}

#[derive(Default)]
struct SessionMeta {
    source: String,
    agent: String,
    known: bool,
    device: Option<known::Id>,
}

/// The address a browser signed in from, as shown on the Sharing page (the forwarded one
/// behind a local proxy).
fn source_ip(req: &Req, peer: SocketAddr) -> IpAddr {
    if !peer.ip().is_loopback() {
        return peer.ip();
    }
    req.headers.get("x-forwarded-for").and_then(|v| v.rsplit(',').next()).and_then(|v| v.trim().parse().ok()).unwrap_or(peer.ip())
}

/// A browser's session after the right PIN, with its known-device cookie. Whether that
/// browser is still recognized is decided again here, under the lock `revoke` holds: a
/// sign-in that checked its PIN just as the browser was signed out gets a new id.
fn issue_session(
    secure: bool, stop: Option<&AtomicBool>, source: String, agent: String, known_id: Option<known::Id>,
    devices: Option<(&known::Devices, u64)>,
) -> io::Result<String> {
    let mut tokens = TOKENS.lock().unwrap();
    if stop.is_some_and(|stop| stop.load(Relaxed)) {
        return Err(io::Error::from(io::ErrorKind::Interrupted));
    }
    let known_id = known_id.filter(|id| !REVOKED_DEVICES.lock().unwrap().contains(id));
    let device = devices.and_then(|(key, now)| key.cookie(known_id, now, secure));
    let meta = SessionMeta { source, agent, known: known_id.is_some(), device: device.as_ref().map(|d| d.0) };
    let mut headers = insert_session(&mut tokens, false, secure, meta);
    if let Some((_, cookie)) = device {
        headers.push_str(&cookie);
    }
    Ok(headers)
}

/// A fresh session; returns its Set-Cookie header line.
fn new_session(local: bool, secure: bool, stop: Option<&AtomicBool>, meta: SessionMeta) -> io::Result<String> {
    let mut tokens = TOKENS.lock().unwrap();
    if stop.is_some_and(|stop| stop.load(Relaxed)) {
        return Err(io::Error::from(io::ErrorKind::Interrupted));
    }
    Ok(insert_session(&mut tokens, local, secure, meta))
}

fn insert_session(tokens: &mut Vec<SessionToken>, local: bool, secure: bool, meta: SessionMeta) -> String {
    let tok = random_token();
    let now = wall_now();
    tokens.push(SessionToken {
        value: tok.clone(), issued: Instant::now(), local, secure,
        id: random_token()[..12].to_string(), source: meta.source, agent: meta.agent, known: meta.known, device: meta.device,
        signed_in: now, last_seen: now,
    });
    let secure_attr = if secure { "; Secure" } else { "" };
    // (The app's token means nothing once the app quits, whatever its cookie's age.)
    let age = if local { 365 * 24 * 3600 } else { SESSION_TTL.as_secs() };
    format!("Set-Cookie: itda={tok}; Path=/; HttpOnly; SameSite=Strict; Max-Age={age}{secure_attr}\r\n")
}

/// Local listener: an app window opens /auth?t=<token>&open=<id>, gets a session cookie
/// and goes straight to that connection.
fn local_auth(c: &mut TcpStream, req: &Req) -> io::Result<()> {
    let arg = |k: &str| req.query.split('&').find_map(|kv| kv.strip_prefix(k)).unwrap_or("");
    let good = LOCAL.lock().unwrap().as_ref().is_some_and(|(_, t)| eq_ct(t.as_bytes(), arg("t=").as_bytes()));
    if !good {
        return respond(c, "403 Forbidden", "text/plain", "", b"forbidden");
    }
    let open: String = arg("open=").chars().filter(|c| c.is_ascii_alphanumeric() || *c == '-').collect();
    let trace = if arg("trace=") == "1" { "&trace=1" } else { "" };
    // The windows share one cookie: a new one only when there is none that works.
    let cookie = if authed(req, true, false) { String::new() } else { new_session(true, false, None, SessionMeta::default())? };
    respond(c, "302 Found", "text/plain", &format!("{cookie}Location: /?open={open}{trace}\r\n"), b"")
}

/// The address-book entry that stands for this PC itself (when "Share this PC" is on).
pub const THIS_PC: &str = "this-pc";

fn hosts_json() -> serde_json::Value {
    let hosts = store::load_hosts();
    let accounts = store::load_accounts();
    #[cfg_attr(not(windows), allow(unused_mut))]
    let mut list: Vec<_> = hosts
        .iter()
        // A files-only device has no screen to show here.
        .filter(|h| !h.is_files())
        .map(|h| {
            let login = store::resolve(h, &accounts);
            json!({
                "id": h.id,
                "label": h.label(),
                "name": h.name,
                "host": h.host,
                "user": login.user,
                "own_user": h.user,
                "account": h.account,
                "group": h.group,
                "groups": h.groups,
                "favorite": h.favorite,
                "kind": if h.is_rdp() { "rdp" } else { "vnc" },
                "os": if h.is_rdp() { "windows" } else if h.os.is_empty() { "mac" } else { h.os.as_str() },
                "ssh": h.ssh.on,
                "ssh_user": h.ssh.user,
                "ssh_port": h.ssh.port,
                "rdp": h.is_rdp(),
                "has_pw": login.pass.is_some(),
                "remote_size": h.remote_size,
                "remote_name": h.remote_name,
                "opts": h.opts,
                "hp": h.hp,
                // An alternate high-performance transport, using this profile's login and options.
                "hp_via": crate::hp_upgrade::alternate_route(h, &hosts, &login).is_some(),
                "last_used": h.last_used,
                // The preview's version (its time), 0 = none: part of its URL, so it's cached
                // until it changes.
                "thumb": std::fs::metadata(store::shown_thumb_path(&h.id))
                    .and_then(|m| m.modified())
                    .map_or(0, |t| t.duration_since(std::time::UNIX_EPOCH).map_or(1, |d| d.as_secs().max(1))),
            })
        })
        .collect();
    #[cfg(windows)]
    if crate::share::running().is_some() {
        let name = std::env::var("COMPUTERNAME").unwrap_or_else(|_| "Windows".into());
        list.insert(0, json!({"id": THIS_PC, "label": tr!("gw.thisPc", name = name), "host": name, "this": true, "kind": "vnc", "os": "windows", "has_pw": true}));
    }
    json!(list)
}

/// Devices nearby that aren't in the address book yet: Bonjour on this network plus the
/// Tailscale tailnet, with what kind of device each probably is.
fn nearby_json() -> serde_json::Value {
    let ts = std::thread::spawn(|| crate::tailscale::status(None, false));
    let mut out: Vec<serde_json::Value> = crate::mdns::browse(Duration::from_millis(1500))
        .found.into_iter()
        // A browser opens screens: a device found only through SSH has none.
        .filter(|f| !f.files_only)
        .map(|f| {
            let os = if f.os == "windows" { "windows" } else { "mac" };
            // A PC with Itda but sharing off can still be opened over Remote Desktop.
            let kind = if os == "windows" && !f.share && f.rdp { "rdp" } else { "vnc" };
            json!({"name": f.name, "host": f.host, "os": os, "kind": kind, "via": "lan", "off": f.itda && !f.share && kind != "rdp"})
        })
        .collect();
    if let Ok(st) = ts.join() {
        if st.running {
            for p in st.peers.iter().filter(|p| p.online && !p.files_only) {
                let (os, kind) = match p.os.as_str() {
                    "macOS" => ("mac", "vnc"),
                    "windows" => ("windows", "rdp"),
                    "linux" => ("linux", "vnc"),
                    _ => continue,
                };
                let host = if p.dns.is_empty() { p.ip.clone() } else { p.dns.clone() };
                out.push(json!({"name": p.name, "host": host, "os": os, "kind": kind, "via": "tailscale"}));
            }
        }
    }
    // (A files-only connection to the same address doesn't make its screen "saved".)
    let book: Vec<String> = store::load_hosts().iter().filter(|h| !h.is_files()).map(|h| tunnel::split_host(&h.host, 0).0.to_ascii_lowercase()).collect();
    let me = this_machine().to_ascii_lowercase();
    out.retain(|f| {
        let h = tunnel::split_host(f["host"].as_str().unwrap_or(""), 0).0.to_ascii_lowercase();
        let name = f["name"].as_str().unwrap_or("").to_ascii_lowercase();
        !book.contains(&h) && (me.is_empty() || (name != me && h.trim_end_matches(".local") != me && !h.starts_with(&format!("{me}."))))
    });
    json!(out)
}

/// This computer's network name (to leave it out of "nearby").
fn this_machine() -> String {
    #[cfg(windows)]
    return std::env::var("COMPUTERNAME").unwrap_or_default();
    #[cfg(not(windows))]
    return std::process::Command::new("/usr/sbin/scutil")
        .args(["--get", "LocalHostName"])
        .output()
        .ok()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .unwrap_or_default();
}

fn accounts_json() -> serde_json::Value {
    let hosts = store::load_hosts();
    json!(store::load_accounts()
        .iter()
        .map(|a| json!({
            "id": a.id,
            "name": a.name,
            "user": a.user,
            "ssh_key": a.ssh_key,
            "has_pw": store::get_password(&store::acct_key(&a.id)).is_some(),
            "uses": hosts.iter().filter(|h| h.account == a.id).count(),
        }))
        .collect::<Vec<_>>())
}

/// Applies an address-book change through the home window (so its list stays in step);
/// set by the home. Returns once the change is saved.
pub static ON_EDIT: std::sync::OnceLock<fn(serde_json::Value) -> io::Result<()>> = std::sync::OnceLock::new();
/// Per connection attempt (device id + the viewer's attempt token): whether it got
/// high-performance sharing ({"hp":bool,"reason"}). Kept 10 minutes.
static MODES: Mutex<std::collections::BTreeMap<String, (Instant, serde_json::Value)>> = Mutex::new(std::collections::BTreeMap::new());
thread_local! {
    /// The session (public id) of the request this connection thread serves.
    static SESSION: std::cell::RefCell<String> = const { std::cell::RefCell::new(String::new()) };
    /// The attempt this connection thread is opening (from the viewer's ?attempt=).
    static ATTEMPT: std::cell::RefCell<String> = const { std::cell::RefCell::new(String::new()) };
    /// This connection is Screen Sharing standing in for a Mac whose screen was locked.
    static LOCKED_FALLBACK: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// The viewer couldn't show this device's high-performance video (?nohp=1): this attempt
    /// uses Screen Sharing whatever the saved choice.
    static NO_HP: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// The viewer's sound for this attempt (?audio=1 or 0; None: the saved choice). A Remote
    /// Desktop takes the host's sound only when it's on.
    static AUDIO: std::cell::Cell<Option<bool>> = const { std::cell::Cell::new(None) };
    /// The viewer of this request is this machine's own app (not a browser elsewhere).
    static LOCAL_VIEWER: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// This connection is to the Mac's high-performance sharing (not Screen Sharing): the saved
    /// connection it goes through, which may be another one of the same Mac.
    static HP_LIVE: std::cell::RefCell<Option<String>> = const { std::cell::RefCell::new(None) };
}
/// How long the Screen Sharing session that unlocked a Mac outlives the last connection to it:
/// the viewer may be reconnecting (to high-performance once it's unlocked, back to Screen
/// Sharing after video it couldn't decode, after a drop).
#[cfg(not(test))]
const LOCKED_FALLBACK_LINGER: Duration = Duration::from_secs(10);
#[cfg(test)]
const LOCKED_FALLBACK_LINGER: Duration = Duration::from_millis(500);
/// Per device: connections open to it now, and the Screen Sharing sessions kept from unlocking
/// it (how each ends). macOS locks a screen again when the Screen Sharing session that unlocked
/// it ends (seen on jiun-iMac: the high-performance capture lost its display seconds later), so
/// such a session belongs to the device, not to one connection: it lasts while any connection
/// to that device does (whichever way it went: high-performance, Screen Sharing, a second
/// viewer), and ends `LOCKED_FALLBACK_LINGER` after the last one.
#[derive(Default)]
struct Device {
    conns: usize,
    /// Each with when it was kept (a `seq()` stamp, comparable with a connection's `began`).
    kept: Vec<(u64, Box<dyn FnOnce() + Send>)>,
    /// New whenever a connection begins (unique across devices and their entries coming and
    /// going): a pending end from before is called off.
    epoch: u64,
}
static DEVICES: Mutex<std::collections::BTreeMap<String, Device>> = Mutex::new(std::collections::BTreeMap::new());
/// Increasing stamps for connections beginning and sessions being kept, so they can be ordered.
fn seq() -> u64 {
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
}
/// A connection to device `id`, open from before it reaches the device (so a kept session is
/// already held while high-performance sharing takes its time to start) until it's over;
/// `began` is when it began.
struct Conn(String, u64);
impl Conn {
    fn begin(id: &str) -> Conn {
        let mut d = DEVICES.lock().unwrap();
        let dev = d.entry(id.to_string()).or_default();
        dev.conns += 1;
        dev.epoch = seq();
        Conn(id.to_string(), dev.epoch)
    }
}
impl Drop for Conn {
    fn drop(&mut self) {
        let mut d = DEVICES.lock().unwrap();
        let Some(dev) = d.get_mut(&self.0) else { return };
        dev.conns = dev.conns.saturating_sub(1);
        if dev.conns > 0 {
            return;
        }
        if dev.kept.is_empty() {
            d.remove(&self.0);
            return;
        }
        let (id, epoch) = (self.0.clone(), dev.epoch);
        drop(d);
        crate::log!("web viewer {id}: the Screen Sharing session that unlocked it ends in {}s unless a viewer comes back", LOCKED_FALLBACK_LINGER.as_secs());
        std::thread::spawn(move || {
            std::thread::sleep(LOCKED_FALLBACK_LINGER);
            let mut d = DEVICES.lock().unwrap();
            if !d.get(&id).is_some_and(|dev| dev.conns == 0 && dev.epoch == epoch) {
                return; // someone connected again meanwhile
            }
            let ends = d.remove(&id).map(|dev| dev.kept).unwrap_or_default();
            drop(d);
            ends.into_iter().for_each(|(_, end)| end());
            crate::log!("web viewer {id}: ended the Screen Sharing session that unlocked it");
        });
    }
}
/// This connection's Screen Sharing session unlocked device `id` (or may yet): keep it for the
/// device. Called while the connection still counts.
fn keep_unlocked(id: &str, end: Box<dyn FnOnce() + Send>) {
    DEVICES.lock().unwrap().entry(id.to_string()).or_default().kept.push((seq(), end));
}
/// A high-performance session that `began` then (so the Mac was unlocked then) ended because the
/// Mac locked: what was kept before it began holds no unlock any more. End it now rather than
/// let it pile up while a window stays open through lock after lock. (Anything kept after that
/// session began, e.g. by a second viewer, may be what unlocks it next, and stays.)
fn relocked_since(id: &str, began: u64) {
    let stale: Vec<(u64, Box<dyn FnOnce() + Send>)> = {
        let mut d = DEVICES.lock().unwrap();
        let Some(dev) = d.get_mut(id) else { return };
        let (stale, keep) = std::mem::take(&mut dev.kept).into_iter().partition(|(at, _)| *at < began);
        dev.kept = keep;
        stale
    };
    if !stale.is_empty() {
        crate::log!("web viewer {id}: ended {} Screen Sharing session(s) that unlocked it before it locked again", stale.len());
    }
    stale.into_iter().for_each(|(_, end)| end());
}
/// Whether a Screen Sharing session that unlocked device `id` is being kept.
fn keeps_unlocked(id: &str) -> bool {
    DEVICES.lock().unwrap().get(id).is_some_and(|d| !d.kept.is_empty())
}
fn record_mode(id: &str, v: serde_json::Value) {
    let attempt = ATTEMPT.with(|a| a.borrow().clone());
    if attempt.is_empty() {
        return;
    }
    let mut m = MODES.lock().unwrap();
    m.retain(|_, (at, _)| at.elapsed() < Duration::from_secs(600));
    if m.len() < 256 {
        m.insert(format!("{id}\x1f{attempt}"), (Instant::now(), v));
    }
}

/// Add, change or remove a connection or account from the browser.
fn edit(c: &mut TcpStream, req: &Req) -> io::Result<()> {
    let Ok(v) = serde_json::from_slice::<serde_json::Value>(&req.body) else {
        return json_resp(c, "400 Bad Request", api_error("srv.badRequest", tr!("gw.badRequest")));
    };
    let str_of = |k: &str| v.get(k).and_then(|x| x.as_str()).map(|s| s.trim().to_string());
    let id = str_of("id").unwrap_or_default();
    let cmd = match str_of("cmd").as_deref() {
        Some("viewer_opts") => {
            let Some(mut h) = store::load_hosts().into_iter().find(|h| h.id == id) else {
                return json_resp(c, "404 Not Found", api_error("srv.notFound", tr!("gw.notFound")));
            };
            let Ok(opts) = serde_json::from_value::<store::HostOpts>(v["opts"].clone()) else {
                return json_resp(c, "400 Bad Request", api_error("srv.badViewOpts", tr!("gw.badViewOpts")));
            };
            // (Sharing this Mac's folder is this Mac's choice, never a browser's.)
            h.opts = store::HostOpts { drive: h.opts.drive, ..opts };
            json!({"cmd":"save_host","host":h})
        }
        Some("save_host") => {
            let mut h = store::load_hosts().into_iter().find(|h| !id.is_empty() && h.id == id).unwrap_or_default();
            // Only the fields the web editor shows; options stay as the PC set them.
            for (k, f) in [("name", &mut h.name), ("host", &mut h.host), ("user", &mut h.user), ("group", &mut h.group), ("account", &mut h.account)] {
                if let Some(s) = str_of(k) {
                    *f = s;
                }
            }
            // The web editor edits groups as one comma-separated field.
            if str_of("group").is_some() {
                h.groups.clear();
                h.normalize_groups();
            }
            if let Some(k) = str_of("kind") {
                // The web editor doesn't offer files-only devices: editing one keeps its kind.
                h.kind = if k == "rdp" { k } else if h.is_files() { h.kind.clone() } else { String::new() };
            }
            if let Some(os) = str_of("os").filter(|o| ["mac", "windows", "linux"].contains(&o.as_str())) {
                h.os = os;
            }
            if let Some(on) = v.get("ssh").and_then(|x| x.as_bool()) {
                h.ssh.on = on && !h.is_rdp();
            }
            if h.host.is_empty() {
                return json_resp(c, "400 Bad Request", api_error("srv.needAddress", tr!("gw.needAddress")));
            }
            if h.id.is_empty() {
                h.id = store::new_id();
            }
            let pw = str_of("password").filter(|p| !p.is_empty());
            json!({"cmd": "save_host", "host": h, "password": pw, "save_password": if pw.is_some() { json!(true) } else { json!(null) }})
        }
        Some("save_account") => {
            let mut a = store::load_accounts().into_iter().find(|a| !id.is_empty() && a.id == id).unwrap_or_default();
            for (k, f) in [("name", &mut a.name), ("user", &mut a.user)] {
                if let Some(s) = str_of(k) {
                    *f = s;
                }
            }
            if a.user.is_empty() {
                return json_resp(c, "400 Bad Request", api_error("srv.needUser", tr!("gw.needUser")));
            }
            if a.id.is_empty() {
                a.id = store::new_id();
            }
            json!({"cmd": "save_account", "account": a, "password": str_of("password").unwrap_or_default()})
        }
        Some(k @ ("delete_host" | "delete_account")) if !id.is_empty() && id != THIS_PC => json!({"cmd": k, "id": id}),
        _ => return json_resp(c, "400 Bad Request", api_error("srv.unknownRequest", tr!("gw.unknownRequest"))),
    };
    let saved = ["/host/id", "/account/id", "/id"].iter().find_map(|p| cmd.pointer(p).cloned());
    let Some(save) = ON_EDIT.get() else {
        return json_resp(c, "503 Service Unavailable", api_error("srv.pcNotResponding", tr!("gw.pcNotResponding")));
    };
    match save(cmd) {
        Ok(()) => json_resp(c, "200 OK", json!({"ok": true, "id": saved, "hosts": hosts_json(), "accounts": accounts_json()})),
        Err(e) if e.kind() == io::ErrorKind::TimedOut => {
            json_resp(c, "503 Service Unavailable", api_error("srv.pcNotResponding", tr!("gw.pcNotResponding")))
        }
        Err(e) => {
            crate::log!("web address book: {e}");
            json_resp(c, "500 Internal Server Error", api_error("srv.saveFailed", &tr!("store.saveFailed", error = crate::store::save_error_text(&e))))
        }
    }
}

fn web_device_allowed(policy: Option<&store::Web>, id: &str) -> bool {
    policy.is_none_or(|web| !web.restrict_devices || web.allowed_hosts.iter().any(|allowed| allowed == id))
}

fn web_device_path(path: &str) -> Option<&str> {
    ["/ws/", "/api/mode/", "/api/hp-ready/"].into_iter().find_map(|prefix| path.strip_prefix(prefix))
        .or_else(|| path.strip_prefix("/thumb/").map(|id| id.trim_end_matches(".png")))
}

fn handle(
    mut c: TcpStream, peer: SocketAddr, policy: Option<&store::Web>, credentials: Option<&WebCredentials>,
    stop: &AtomicBool,
) -> io::Result<()> {
    let local = policy.is_none();
    time_limits(&c)?;
    let mut r = BufReader::new(c.try_clone()?);
    let req = read_req(&mut r)?;
    if stop.load(Relaxed) {
        return Ok(());
    }
    let secure = !local && forwarded_https(&req, peer);
    let session = session_of(&req, local, secure);
    let ok = session.is_some();
    if ok {
        UNSIGNED.with(|u| u.borrow_mut().take());
    }
    SESSION.with(|s| *s.borrow_mut() = session.unwrap_or_default());
    let can_edit = policy.is_none_or(|web| web.allow_edits && !web.restrict_devices);
    let p = req.path.as_str();
    let device = web_device_path(p);
    if ok && device.is_some_and(|id| id.is_empty() || id.contains('/') || !web_device_allowed(policy, id)) {
        return respond(&mut c, "403 Forbidden", "text/plain", "", b"forbidden");
    }
    match (req.method.as_str(), p) {
        ("GET", "/" | "/index.html") => asset(&mut c, &req, "text/html; charset=utf-8", INDEX.as_bytes()),
        ("GET", "/hp-setup.css") => asset(&mut c, &req, "text/css; charset=utf-8", include_bytes!("../web/hp-setup.css")),
        ("GET", "/hp-setup.js") => asset(&mut c, &req, "text/javascript; charset=utf-8", include_bytes!("../web/hp-setup.js")),
        ("GET", "/i18n.js") => asset(&mut c, &req, "text/javascript; charset=utf-8", crate::i18n::WEB_I18N.as_bytes()),
        ("GET", "/locales/ko.js") => asset(&mut c, &req, "text/javascript; charset=utf-8", crate::i18n::WEB_KO.as_bytes()),
        ("GET", "/locales/en.js") => asset(&mut c, &req, "text/javascript; charset=utf-8", crate::i18n::WEB_EN.as_bytes()),
        ("GET", "/viewer.css") => asset(&mut c, &req, "text/css; charset=utf-8", CSS.as_bytes()),
        ("GET", "/viewer.js") => asset(&mut c, &req, "text/javascript; charset=utf-8", JS.as_bytes()),
        ("GET", "/interaction.js") => asset(&mut c, &req, "text/javascript; charset=utf-8", INTERACTION.as_bytes()),
        ("GET", "/monitors.js") => asset(&mut c, &req, "text/javascript; charset=utf-8", MONITORS.as_bytes()),
        ("GET", "/novnc.min.js") => asset(&mut c, &req, "text/javascript; charset=utf-8", NOVNC.as_bytes()),
        ("GET", "/icon.svg") => asset(&mut c, &req, "image/svg+xml", ICON.as_bytes()),
        ("GET", "/icon-192.png") => asset(&mut c, &req, "image/png", ICON_PNG),
        ("GET", "/manifest.webmanifest") => asset(&mut c, &req, "application/manifest+json", MANIFEST.as_bytes()),
        ("GET", "/icon-512.png") => asset(&mut c, &req, "image/png", ICON_PNG_512),
        ("GET", "/sw.js") => respond(&mut c, "200 OK", "text/javascript; charset=utf-8", "", SW.as_bytes()),
        ("GET", "/auth") if local => local_auth(&mut c, &req),
        ("POST", "/api/login") if same_origin(&req) && !local => {
            let credentials = credentials.ok_or_else(|| io::Error::other("web viewer credentials unavailable"))?;
            login(&mut c, &req, peer, secure, credentials, stop)
        }
        ("POST", "/api/logout") if ok && same_origin(&req) => {
            if let Some(t) = token_of(&req) {
                sign_out(t);
                sessions_changed();
            }
            respond(&mut c, "200 OK", "application/json", "Set-Cookie: itda=; Path=/; Max-Age=0\r\n", b"{}")
        }
        (_, "/api/me") => {
            // The viewer's wheel follows the app's Mac scroll setting.
            let scroll = ok.then(|| {
                let st = store::load_settings();
                json!({"mac": st.mac_scroll})
            });
            // Whether that attempt's connection is still open here (said to a session past its
            // 12 hours too: its open screens go on).
            let viewing = attempt_of(&req.query).map(|a| attempt_open(&a));
            json_resp(&mut c, if ok { "200 OK" } else { "401 Unauthorized" }, json!({"ok": ok, "local": local, "scroll": scroll, "secure": secure, "viewing": viewing}))
        }
        (_, "/api/hosts") if ok => {
            let mut hosts = hosts_json();
            if let Some(list) = hosts.as_array_mut() {
                list.retain(|host| host["id"].as_str().is_some_and(|id| web_device_allowed(policy, id)));
            }
            json_resp(&mut c, "200 OK", hosts)
        }
        ("GET", "/api/nearby") if ok && can_edit => json_resp(&mut c, "200 OK", nearby_json()),
        ("GET", "/api/accounts") if ok && can_edit => json_resp(&mut c, "200 OK", accounts_json()),
        // How the last connection to a device with high-performance mode on was made.
        ("GET", _) if ok && p.starts_with("/api/mode/") => {
            let id = device.unwrap_or_default();
            let attempt = req.query.split('&').find_map(|kv| kv.strip_prefix("attempt=")).unwrap_or("");
            let mode = MODES.lock().unwrap().get(&format!("{id}\x1f{attempt}")).map(|(_, v)| v.clone());
            json_resp(&mut c, "200 OK", mode.unwrap_or(serde_json::Value::Null))
        }
        // Whether that Mac's high-performance sharing would take a connection now (a viewer on
        // Screen Sharing because the screen was locked asks until it's unlocked).
        ("GET", _) if ok && p.starts_with("/api/hp-ready/") => {
            let id = device.unwrap_or_default();
            let hosts = store::load_hosts();
            let ready = match hosts.iter().find(|h| h.id == id) {
                None => json!({"ready": false}),
                Some(host) => {
                    let login = store::resolve(host, &store::load_accounts());
                    let pass = local.then(|| typed(id)).flatten().or_else(|| login.pass.clone());
                    let ready = pass.and_then(|pass| {
                        let route = if host.hp.on { Some(host.reachable()) } else { crate::hp_upgrade::alternate_route(host, &hosts, &login).map(known_hp_route) };
                        route.zip(Some(pass))
                    });
                    match ready {
                        None => json!({"ready": false}),
                        Some((route, pass)) => match open_hp(&route, &login, &pass) {
                            Ok(_) => json!({"ready": true}),
                            Err(e) => json!({"ready": false, "locked": locked_refusal(&e)}),
                        },
                    }
                }
            };
            json_resp(&mut c, "200 OK", ready)
        }
        ("POST", "/api/edit") if ok && same_origin(&req) && can_edit => edit(&mut c, &req),
        ("GET", "/api/accounts" | "/api/nearby") | ("POST", "/api/edit") if ok && !can_edit => {
            json_resp(&mut c, "403 Forbidden", api_error("srv.readOnlyBook", tr!("gw.readOnlyBook")))
        }
        ("GET", _) if ok && p.starts_with("/thumb/") => {
            let id = device.unwrap_or_default();
            // (The id is checked before it becomes a path: on Windows a "\\\\host\\share" one
            // would otherwise reach out over SMB.)
            let id = Some(id).filter(|id| !id.is_empty() && id.chars().all(|c| c.is_ascii_hexdigit()));
            match id.and_then(|id| std::fs::read(store::shown_thumb_path(id)).ok()) {
                // Asked for by version (?v=), so the browser may keep it.
                Some(b) => send(&mut c, "200 OK", "image/png", "private, max-age=86400", "", &b),
                None => respond(&mut c, "404 Not Found", "text/plain", "", b"not found"),
            }
        }
        ("GET", _) if p.starts_with("/ws/") => {
            if !ok || !same_origin(&req) {
                return respond(&mut c, "403 Forbidden", "text/plain", "", b"forbidden");
            }
            let id = device.unwrap_or_default();
            let Some(key) = req.headers.get("sec-websocket-key").cloned() else {
                return respond(&mut c, "400 Bad Request", "text/plain", "", b"websocket expected");
            };
            // noVNC asks for the "binary" subprotocol; echo it when offered.
            let proto = req
                .headers
                .get("sec-websocket-protocol")
                .filter(|v| v.split(',').any(|p| p.trim() == "binary"))
                .map_or(String::new(), |_| "Sec-WebSocket-Protocol: binary\r\n".into());
            write!(c, "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {}\r\n{proto}\r\n", ws::accept_key(&key))?;
            c.set_read_timeout(None)?;
            crate::log!("web {peer}: viewer for {id}");
            // The viewer's size, for a Remote Desktop that can match it.
            let arg = |k: &str| req.query.split('&').find_map(|kv| kv.strip_prefix(k)).and_then(|v| v.parse::<u32>().ok());
            let size = arg("w=").zip(arg("h="));
            // (Tells this attempt's high-performance outcome apart from another viewer's.)
            let attempt = attempt_of(&req.query).unwrap_or_default();
            // (Until this connection ends, however it does.)
            let _viewing = Viewing::track(&attempt);
            ATTEMPT.with(|a| *a.borrow_mut() = attempt);
            LOCKED_FALLBACK.with(|l| l.set(false));
            HP_LIVE.with(|l| l.borrow_mut().take());
            NO_HP.with(|n| n.set(req.query.split('&').any(|kv| kv == "nohp=1")));
            LOCAL_VIEWER.with(|l| l.set(local));
            AUDIO.with(|a| a.set(req.query.split('&').find_map(|kv| match kv {
                "audio=1" => Some(true),
                "audio=0" => Some(false),
                _ => None,
            })));
            let approved_key = req.query.split('&').find_map(|kv| kv.strip_prefix("rdp_key="))
                .filter(|key| key.len() == 64 && key.bytes().all(|byte| byte.is_ascii_hexdigit()));
            let rdp_trust = if can_edit { RdpTrust::CanConfirm(approved_key) } else { RdpTrust::KnownOnly };
            proxy(c, id, peer, local, size, rdp_trust, stop)
        }
        (_, _) if p.starts_with("/api/") || p.starts_with("/thumb/") => {
            json_resp(&mut c, "401 Unauthorized", api_error("srv.loginRequired", tr!("gw.loginRequired")))
        }
        _ => respond(&mut c, "404 Not Found", "text/plain", "", b"not found"),
    }
}

// ---------------------------------------------------------------- RFB relay

/// Log in to the device, then act as a no-auth RFB server for the browser and pipe bytes.
fn proxy(c: TcpStream, id: &str, peer: SocketAddr, local: bool, size: Option<(u32, u32)>, rdp_trust: RdpTrust<'_>, stop: &AtomicBool) -> io::Result<()> {
    // (Holds a Screen Sharing session kept from unlocking this device until it's over.)
    let conn = Conn::begin(id);
    let tx = ws::Sender::new(c.try_clone()?);
    // (Removed from LIVE however this connection ends.)
    let _live = if local { None } else { Some(LiveConn::track(&c, stop)?) };
    let fail = |code: u16, why: String| {
        crate::log!("web viewer {id}: {why}");
        tx.close(code, &why);
        Ok(())
    };
    let mut tunnel: Option<Arc<Tunnel>> = None;
    #[cfg(not(windows))]
    let _ = peer;
    let raw = if id == THIS_PC {
        // The PIN already proved who this is, so no "allow?" prompt at the PC.
        #[cfg(windows)]
        let r = crate::share::open_local(peer);
        #[cfg(not(windows))]
        let r = Err(io::Error::new(io::ErrorKind::ConnectionRefused, tr!("gw.noScreenSharing")));
        r
    } else {
        let hosts = store::load_hosts();
        let Some(host) = hosts.iter().find(|h| h.id == id && !h.is_files()) else {
            return fail(4004, tr!("gw.notFound").into());
        };
        let login = store::resolve(host, &store::load_accounts());
        let Some(pass) = local.then(|| typed(id)).flatten().or_else(|| login.pass.clone()) else {
            return fail(4001, tr!("gw.noPassword").into());
        };
        open_host(host, &hosts, &login, pass, &mut tunnel, size, rdp_trust)
    };
    let raw = match raw {
        Ok(r) => r,
        Err(e) => {
            let kind = rfb::classify(&e);
            return fail(4000 + kind_code(kind), ssh_auth_hint_code(kind).map(str::to_string).unwrap_or_else(|| e.to_string()));
        }
    };
    // A high-performance session the Mac ends asks it why: one that ended because its screen
    // locked (the capture there shows only the lock screen's picture) or another user took it
    // closes with LOCKED_CLOSE, and the viewer reconnects at once, getting Screen Sharing
    // (where a locked screen can be unlocked).
    let probe = tunnel.clone().zip(HP_LIVE.with(|l| l.borrow().clone())).map(|(t, id)| {
        // (Its password is saved under the connection used, not the one opened.)
        Box::new(move || hp_unavailable(&t, &id)) as Probe
    });
    relay(c, raw, tx, id, tunnel, local, probe, conn.1)
}

fn known_hp_route(route: &store::Host) -> store::Host {
    let mut route = route.reachable();
    crate::hp_upgrade::require_known_host(&mut route);
    route
}

enum RdpTrust<'a> {
    KnownOnly,
    CanConfirm(Option<&'a str>),
}

fn verify_rdp_key(id: &str, observed: &str, approval: RdpTrust<'_>) -> io::Result<()> {
    check_rdp_key(store::try_rdp_key(id)?.as_deref(), observed, approval, |key| store::set_rdp_key(id, key))
}

fn check_rdp_key(saved: Option<&str>, observed: &str, approval: RdpTrust<'_>, pin: impl FnOnce(&str) -> io::Result<()>) -> io::Result<()> {
    if let Some(saved) = saved {
        if saved == observed {
            return Ok(());
        }
        return Err(rfb::kinded(io::ErrorKind::PermissionDenied, "rdp_changed_key", tr!("rdp.keyChanged")));
    }
    match approval {
        RdpTrust::CanConfirm(Some(expected)) if expected == observed => pin(observed),
        RdpTrust::CanConfirm(_) => Err(rfb::kinded(io::ErrorKind::PermissionDenied, "rdp_confirm_key", observed)),
        RdpTrust::KnownOnly => Err(rfb::kinded(io::ErrorKind::PermissionDenied, "rdp_needs_owner", tr!("rdp.confirmInApp"))),
    }
}

/// The folder a Remote Desktop gets as a drive: this Mac's ~/Itda, when the connection allows
/// it and the viewer is this Mac's own (a folder here is no use to a viewer elsewhere).
fn rdp_drive(allowed: bool) -> Option<std::path::PathBuf> {
    if !allowed || !LOCAL_VIEWER.with(|l| l.get()) {
        return None;
    }
    #[cfg(target_os = "macos")]
    match crate::rdp_drive::folder() {
        Ok(dir) => return Some(dir),
        Err(e) => crate::log!("rdp drive: no shared folder: {e}"),
    }
    None
}

fn open_host(profile: &store::Host, hosts: &[store::Host], login: &store::Login, pass: String, tunnel: &mut Option<Arc<Tunnel>>, size: Option<(u32, u32)>, rdp_trust: RdpTrust<'_>) -> io::Result<rfb::Raw> {
    let host = &profile.reachable();
    let at_lan = !host.key_alias.is_empty();
    if host.is_rdp() {
        if at_lan && store::try_rdp_key(&host.id)?.is_none() {
            return Err(rfb::denied(tr!("gw.lanUnverified")));
        }
        let sound = AUDIO.with(|a| a.get()).unwrap_or(host.opts.audio);
        let drive = rdp_drive(host.opts.drive);
        let shared = drive.is_some();
        let raw = crate::rdp::open(&host.host, &login.user, &pass, size.filter(|_| host.opts.resize), host.opts.clipboard, sound, drive, |key| {
            verify_rdp_key(&host.id, key, if at_lan { RdpTrust::KnownOnly } else { rdp_trust })
        })?;
        // The viewer offers the folder only for a connection that really shares it.
        if shared {
            record_mode(&host.id, json!({"drive": true}));
        }
        return Ok(raw);
    }
    // Itda's high-performance sharing on this Mac: through SSH to its loopback port. If it
    // can't be reached (Itda not running there, SSH refused), fall back to the usual way.
    let alias = (!host.hp.on).then(|| crate::hp_upgrade::alternate_route(profile, hosts, login)).flatten();
    let hp = host.hp.on || alias.is_some();
    if hp && NO_HP.with(|n| n.get()) {
        crate::log!("high-performance sharing on {}: the viewer couldn't decode its video, using Screen Sharing", host.host);
        // (Why it used Screen Sharing: the viewer said it couldn't show the video.)
        record_mode(&host.id, json!({"hp": false, "setup": false, "locked": false, "reason": tr!("gw.hpUndecodable"), "code": "srv.hpUndecodable"}));
    } else if hp {
        let route = alias.map(known_hp_route);
        match open_hp(route.as_ref().unwrap_or(host), login, &pass) {
            Ok((t, raw)) => {
                *tunnel = Some(t);
                HP_LIVE.with(|l| *l.borrow_mut() = Some(route.as_ref().unwrap_or(host).id.clone()));
                record_mode(&host.id, json!({"hp": true}));
                // (Screen Sharing kept from unlocking this Mac lasts as long as this connection.)
                if keeps_unlocked(&host.id) {
                    crate::log!("high-performance sharing on {}: keeping the Screen Sharing session that unlocked it", host.host);
                }
                return Ok(raw);
            }
            Err(e) if at_lan && !host.ssh.on => return Err(e), // (plain VNC can't check the device there)
            Err(e) => {
                crate::log!("high-performance sharing on {} unavailable, using Screen Sharing: {e}", host.host);
                // The viewer shows what it actually got, not the saved choice.
                // Set up again (not retried) when it's high-performance sharing itself that is off
                // or no longer matches; SSH problems keep their own message.
                let setup = e.get_ref().and_then(|r| r.downcast_ref::<HpSetup>()).map(|s| s.code);
                // (Locked, or another user has the screen: either way the viewer watches for it to
                // be over and switches back.)
                let why = unavailable(&e);
                LOCKED_FALLBACK.with(|l| l.set(why.is_some()));
                record_mode(&host.id, json!({"hp": false, "setup": setup.is_some(), "locked": why.is_some(), "other_user": why == Some(Unavailable::OtherUser), "other_user_name": other_user_name(&e), "reason": e.to_string(), "code": setup.or_else(|| hp_fallback_code(&e))}));
            }
        }
    }
    let creds = Creds { user: login.user.clone(), pass: pass.clone() };
    if host.ssh.on {
        let cfg = SshCfg::screen(&host.host, &host.ssh, login, pass, host.key_alias.clone());
        let t = Tunnel::open(cfg)?;
        let a = t.addr()?;
        *tunnel = Some(t);
        rfb::open(&a, &creds)
    } else if at_lan {
        Err(rfb::denied(tr!("gw.lanSshOnly")))
    } else {
        rfb::open(&rfb::addr(&host.host), &creds)
    }
}

/// The connection's password for SSH (saved, or typed for it); the server's own for VNC.
/// High-performance sharing itself is off or out of step on that Mac (SSH worked): setting it
/// up again is the fix, not a retry.
#[derive(Debug)]
pub(crate) struct HpSetup {
    /// The web viewer's message for it (srv.*).
    code: &'static str,
    text: &'static str,
}
impl std::fmt::Display for HpSetup {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result { f.write_str(self.text) }
}
impl std::error::Error for HpSetup {}

pub(crate) fn open_hp(host: &store::Host, login: &store::Login, ssh_pass: &str) -> io::Result<(Arc<Tunnel>, rfb::Raw)> {
    let setup = |code, text| io::Error::new(io::ErrorKind::NotFound, HpSetup { code, text });
    let pass = store::get_password(&crate::hp_upgrade::password_key(&host.id)).ok_or_else(|| setup("srv.hpNoPassword", tr!("gw.hpNoPassword")))?;
    let cfg = crate::hp_upgrade::ssh_cfg_with(host, login, ssh_pass.to_string());
    let t = Tunnel::open(cfg.clone())?;
    let quiet = |e: &io::Error| matches!(e.kind(), io::ErrorKind::UnexpectedEof | io::ErrorKind::ConnectionRefused | io::ErrorKind::ConnectionReset | io::ErrorKind::ConnectionAborted);
    let mut raw = rfb::open_within(&t.addr()?, &Creds { user: String::new(), pass: pass.clone() }, HP_GREETING);
    // Nothing answering: Itda may just not be running there (quit, or the Mac restarted). If
    // sharing is on for that Mac, start it in the background and try once more.
    if raw.as_ref().is_err_and(quiet) {
        match crate::hp_upgrade::start_sharing(&cfg) {
            Ok(()) => {
                crate::log!("high-performance sharing on {}: started Itda there", host.host);
                raw = rfb::open(&t.addr()?, &Creds { user: String::new(), pass });
            }
            // At the login window (nobody signed in at the screen): as locked, so the viewer
            // gets Screen Sharing, where one can sign in, and switches back after.
            Err(e) if e.to_string() == tr!("hp.loginWindow") => {
                crate::log!("high-performance sharing on {}: the Mac is at its login window", host.host);
                return Err(rfb::denied(crate::hp_upgrade::SCREEN_LOCKED));
            }
            Err(e) => crate::log!("high-performance sharing on {}: couldn't start Itda there: {e}", host.host),
        }
    }
    let raw = raw.map_err(|e| match e.kind() {
        // Nothing answering behind the tunnel: sharing isn't on, or Itda isn't running there.
        io::ErrorKind::UnexpectedEof | io::ErrorKind::ConnectionRefused | io::ErrorKind::ConnectionReset | io::ErrorKind::ConnectionAborted => setup("srv.hpUnreachable", tr!("gw.hpUnreachable")),
        // The password it has changed (e.g. Itda was reinstalled there).
        io::ErrorKind::PermissionDenied if rfb::auth_failed(&e) => setup("srv.hpPasswordChanged", tr!("gw.hpPasswordChanged")),
        // It takes connections and says nothing: Itda there has frozen. (Setting it up again
        // restarts it.)
        io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock => setup("srv.hpSilent", tr!("gw.hpSilent")),
        _ => e,
    })?;
    Ok((t, raw))
}

/// Itda's sharing speaks the moment it is connected to, and SSH to that Mac works by then: past
/// this it isn't going to, and Screen Sharing shouldn't have to wait any longer.
const HP_GREETING: Duration = Duration::from_secs(6);

/// Prefer language-independent codes for the causes the existing SSH/RFB attempt identified.
fn ssh_auth_hint_code(kind: &str) -> Option<&'static str> {
    match kind {
        "ssh_auth_publickey" => Some("srv.sshAuthPublicKey"),
        "ssh_auth_key_rejected" => Some("srv.sshAuthKeyRejected"),
        "ssh_auth_passphrase" => Some("srv.sshAuthPassphrase"),
        "ssh_auth_agent" => Some("srv.sshAuthAgent"),
        "ssh_auth_password" => Some("srv.sshAuthPassword"),
        "ssh_auth_too_many" => Some("srv.sshAuthTooMany"),
        "ssh_auth_account" => Some("srv.sshAuthAccount"),
        _ => None,
    }
}

fn hp_fallback_code(error: &io::Error) -> Option<&'static str> {
    match rfb::classify(error) {
        "ssh_refused" => Some("srv.hpSshRefused"),
        "ssh_auth" => Some("srv.hpSshAuth"),
        "hp_screen_denied" => Some("srv.hpScreenDenied"),
        kind => ssh_auth_hint_code(kind),
    }
}

/// Why the Mac's high-performance sharing can't show its screen now, from its refusal: locked,
/// or another user's session on it (Screen Sharing stands in either way, and the viewer
/// switches back once it's over).
#[derive(Clone, Copy, Debug, PartialEq)]
enum Unavailable { Locked, OtherUser }
fn unavailable(e: &io::Error) -> Option<Unavailable> {
    let s = e.to_string();
    if s.contains(crate::hp_upgrade::SCREEN_LOCKED) {
        Some(Unavailable::Locked)
    } else if s.contains(crate::hp_upgrade::OTHER_USER) {
        Some(Unavailable::OtherUser)
    } else {
        None
    }
}
/// The account an OTHER_USER refusal names (Itda 1.0.33 and later: "… (june)").
fn other_user_name(e: &io::Error) -> Option<String> {
    let s = e.to_string();
    let rest = &s[s.find(crate::hp_upgrade::OTHER_USER)? + crate::hp_upgrade::OTHER_USER.len()..];
    let name = rest.strip_prefix(" (")?.split(')').next()?;
    (!name.is_empty() && name.len() <= 64).then(|| name.to_string())
}
fn locked_refusal(e: &io::Error) -> bool {
    unavailable(e).is_some()
}

/// Close code for a high-performance session that ended because the Mac's screen locked or
/// another user took it (the viewer reconnects at once and gets Screen Sharing).
const LOCKED_CLOSE: u16 = 4030;
/// The close reasons the gateway gives itself are the web viewer's message IDs (srv.* in
/// web/locales/): the viewer may be in another language than this PC, and shows any other
/// reason (an error from the device) as it is.
fn unavailable_close_text(u: Unavailable) -> &'static str {
    match u {
        Unavailable::Locked => "srv.hpLocked",
        Unavailable::OtherUser => "srv.hpOtherUser",
    }
}

type Probe = Box<dyn FnOnce() -> Option<Unavailable> + Send>;

/// Asks the Mac's high-performance sharing, through the session's own tunnel (no new SSH login,
/// and none at all once that's gone), whether it refuses now because its screen is locked or
/// another user has it.
fn hp_unavailable(t: &Tunnel, id: &str) -> Option<Unavailable> {
    let addr = t.live_addr()?;
    let pass = store::get_password(&crate::hp_upgrade::password_key(id))?;
    // Bounded: a stalled forward mustn't keep the viewer frozen or hold up cleanup. A late
    // answer is dropped (the attempt ends with its own timeouts; it holds no tunnel).
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(rfb::open(&addr, &Creds { user: String::new(), pass }).err().and_then(|e| unavailable(&e)));
    });
    rx.recv_timeout(HP_LOCKED_PROBE).ok().flatten()
}
/// How long the gateway waits for that answer.
const HP_LOCKED_PROBE: Duration = Duration::from_secs(3);

/// How to close the viewer's side once the device ended the session, given why that Mac can't
/// show its screen now (asked of high-performance sharing only).
fn device_closed(why: Option<Unavailable>) -> (u16, &'static str) {
    match why {
        Some(u) => (LOCKED_CLOSE, unavailable_close_text(u)),
        None => (1000, "srv.deviceClosed"),
    }
}

/// How to close it when a Remote Desktop session was ended on purpose: the viewer says so and
/// doesn't sign in again on its own.
fn rdp_ended(why: crate::rdp::Ended) -> (u16, &'static str) {
    match why {
        crate::rdp::Ended::SignedOut => (4040, "srv.rdpSignedOut"),
        crate::rdp::Ended::TakenOver => (4041, "srv.rdpTakenOver"),
        crate::rdp::Ended::ByPc => (4042, "srv.rdpEndedByPc"),
    }
}

#[allow(clippy::too_many_arguments)]
fn relay(c: TcpStream, raw: rfb::Raw, tx: ws::Sender, id: &str, tunnel: Option<Arc<Tunnel>>, local: bool, probe: Option<Probe>, began: u64) -> io::Result<()> {
    let rfb::Raw { reader, mut writer, server_init, ended, apple, .. } = raw;
    let _local_relay=if local {Some(LocalRelay::track(id,&c,&writer)?)} else {None};
    // The handshake timeout must not cut a quiet (unchanging) screen. (Lifted on the socket that
    // reads: on Windows a clone has a timeout of its own.)
    reader.get_ref().0.set_read_timeout(None)?;

    // Our side of the handshake towards the browser: RFB 3.8, security None. A Mac's Screen
    // Sharing keeps its own version (noVNC takes it as 3.8): the viewer treats its clipboard apart.
    let mut rx = ws::Receiver::new(c.try_clone()?, tx.clone());
    tx.binary(if apple { b"RFB 003.889\n" } else { b"RFB 003.008\n" })?;
    let mut v = [0u8; 12];
    rx.read_exact(&mut v)?;
    tx.binary(&[1, 1])?;
    let mut pick = [0u8; 1];
    rx.read_exact(&mut pick)?;
    tx.binary(&[0, 0, 0, 0])?;
    let mut shared = [0u8; 1];
    rx.read_exact(&mut shared)?;
    tx.binary(&server_init)?;

    // Mac → browser on its own thread; browser → Mac here.
    let down = tx.clone();
    let mac_sock = writer.try_clone()?;
    let mut reader = reader;
    // The viewer left first (its side ended this relay): no reason to ask the device for.
    let viewer_left = Arc::new(AtomicBool::new(false));
    let (left, who) = (viewer_left.clone(), id.to_string());
    // Whatever the 1 MB read buffer holds goes out as one message: no copy into a smaller
    // buffer first, and fewer, larger messages for the browser to handle.
    let pump = std::thread::spawn(move || {
        let device_ended = loop {
            let n = match reader.fill_buf() {
                Ok([]) | Err(_) => break true,
                Ok(b) => {
                    if down.binary(b).is_err() {
                        break false;
                    }
                    b.len()
                }
            };
            reader.consume(n);
        };
        let viewer_gone = !device_ended || left.load(std::sync::atomic::Ordering::Acquire);
        // (Asked only when the device ended it: a viewer that left needs no reason.)
        let unavailable = probe.filter(|_| !viewer_gone).and_then(|p| p());
        let (code, why) = match ended.as_ref().and_then(|e| e.get()) {
            Some(e) => rdp_ended(*e),
            None => device_closed(unavailable),
        };
        if code == LOCKED_CLOSE {
            crate::log!("web viewer {who}: that Mac's screen became unavailable during high-performance sharing ({why}); the viewer reconnects through Screen Sharing");
        }
        if unavailable == Some(Unavailable::Locked) {
            relocked_since(&who, began);
        }
        down.close(code, why);
    });
    let mut buf = vec![0u8; 1 << 16];
    let viewer_ended = loop {
        match rx.read(&mut buf) {
            Ok(0) | Err(_) => break true,
            Ok(n) => {
                if writer.write_all(&buf[..n]).is_err() {
                    break false;
                }
            }
        }
    };
    if viewer_ended {
        viewer_left.store(true, std::sync::atomic::Ordering::Release);
    }
    let end = move || {
        let _ = mac_sock.shutdown(Shutdown::Both);
        let _ = pump.join();
        drop(tunnel);
    };
    if LOCKED_FALLBACK.with(|l| l.get()) {
        // (The viewer may be switching to high-performance now that it's unlocked.)
        crate::log!("web viewer {id}: closed; its Screen Sharing session stays for the switch");
        keep_unlocked(id, Box::new(end));
        return Ok(());
    }
    end();
    crate::log!("web viewer {id}: closed");
    Ok(())
}

/// Stable close codes so the page can explain what happened.
fn kind_code(kind: &str) -> u16 {
    match kind {
        "auth" => 10,
        "need_user" => 11,
        "refused" => 12,
        "timeout" | "unreachable" => 13,
        "dns" => 14,
        kind if tunnel::is_auth_failure(kind) => 20,
        "ssh_hostkey" => 21,
        "ssh_refused" => 22,
        "ssh_missing" => 23,
        "reset" => 24,
        "rfb_refused" => 25,
        "ssh_unknown_key" => 26,
        "declined" => 27,
        "not_vnc" => 28,
        "rdp_confirm_key" => 35,
        "rdp_needs_owner" => 36,
        "rdp_changed_key" => 37,
        // (4040-4042: a session that ended, see rdp_ended.)
        "rdp_access" => 43,
        "rdp_nla" => 44,
        _ => 99,
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_taken_port_is_explained_without_the_system_text() {
        use super::*;
        let taken = TcpListener::bind(("0.0.0.0", 0)).unwrap();
        let port = taken.local_addr().unwrap().port();
        let e = port_error(port, TcpListener::bind(("0.0.0.0", port)).unwrap_err());
        assert_eq!(e.to_string(), tr!("pcshare.portInUse", port = port));
        assert!(!e.to_string().contains("os error"), "{e}");
    }
    /// Answers the page must not take for a dropped line, or for a wrong password.
    #[test]
    fn refusals_have_codes_of_their_own() {
        use super::*;
        let declined = rfb::denied("The person at this PC declined");
        assert_eq!(4000 + kind_code(rfb::classify(&declined)), 4027);
        assert_eq!(4000 + kind_code("not_vnc"), 4028);
        assert_eq!(4000 + kind_code("rdp_access"), 4043);
        assert_eq!(4000 + kind_code("rdp_nla"), 4044);
    }

    #[test]
    fn hp_fallback_codes_require_observed_failures() {
        use super::*;
        let refused = tunnel::classify("ssh: connect to host test port 22: Connection refused");
        assert_eq!(hp_fallback_code(&refused), Some("srv.hpSshRefused"));
        let denied = rfb::kinded(io::ErrorKind::PermissionDenied, "hp_screen_denied", "Screen Recording is disabled");
        assert_eq!(hp_fallback_code(&denied), Some("srv.hpScreenDenied"));
        assert_eq!(hp_fallback_code(&io::ErrorKind::TimedOut.into()), None);
    }

    #[test]
    fn proxy_https_cookies_stay_on_the_https_listener_path() {
        use super::*;
        let mut request = Req {
            method: "GET".into(),
            path: "/api/me".into(),
            query: String::new(),
            headers: HashMap::from([("x-forwarded-proto".into(), "https".into())]),
            body: Vec::new(),
        };
        assert!(forwarded_https(&request, "127.0.0.1:8080".parse().unwrap()));
        assert!(!forwarded_https(&request, "192.0.2.1:8080".parse().unwrap()));
        let cookie = new_session(false, true, None, SessionMeta::default()).unwrap();
        assert!(cookie.contains("; Secure"));
        assert!(new_session(false, true, Some(&AtomicBool::new(true)), SessionMeta::default()).is_err());
        let value = cookie.strip_prefix("Set-Cookie: ").unwrap().split(';').next().unwrap();
        request.headers.insert("cookie".into(), value.into());
        assert!(authed(&request, false, true));
        assert!(!authed(&request, false, false));
        assert!(!authed(&request, true, true));
    }

    #[test]
    fn viewer_me_reports_https_only_from_a_loopback_proxy() {
        use super::*;
        let policy = store::Web::default();
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        for (peer, forwarded, secure) in [
            ("127.0.0.1:5000", "", false),
            ("127.0.0.1:5000", "X-Forwarded-Proto: https\r\n", true),
            ("192.0.2.1:5000", "X-Forwarded-Proto: https\r\n", false),
        ] {
            let mut client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
            client.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
            write!(client, "GET /api/me HTTP/1.1\r\nHost: localhost\r\n{forwarded}\r\n").unwrap();
            let (server, _) = listener.accept().unwrap();
            handle(server, peer.parse().unwrap(), Some(&policy), None, &AtomicBool::new(false)).unwrap();
            let mut response = String::new();
            client.read_to_string(&mut response).unwrap();
            assert!(response.starts_with("HTTP/1.1 401"));
            let body: serde_json::Value = serde_json::from_str(response.split_once("\r\n\r\n").unwrap().1).unwrap();
            assert_eq!(body["secure"], secure);
        }
    }

    /// Two browsers signed in; the Sharing page signs one out: only its API calls and viewer
    /// stop, and its known-device cookie is no longer recognized. The other keeps working.
    #[test]
    fn signing_out_one_browser_leaves_the_other() {
        use super::*;
        use std::io::Read;
        let policy = store::Web::default();
        let credentials = WebCredentials {
            pin: zeroize::Zeroizing::new("123456".into()),
            known_devices: Some(known::Devices::new(&[42; 32])),
        };
        let exchange = |method: &str, path: &str, cookie: &str, ua: &str, body: &str| {
            let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
            let mut client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
            client.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
            write!(client, "{method} {path} HTTP/1.1\r\nHost: localhost\r\nCookie: {cookie}\r\nUser-Agent: {ua}\r\nContent-Length: {}\r\n\r\n{body}", body.len()).unwrap();
            let (server, peer) = listener.accept().unwrap();
            handle(server, peer, Some(&policy), Some(&credentials), &AtomicBool::new(false)).unwrap();
            let mut response = String::new();
            client.read_to_string(&mut response).unwrap();
            response
        };
        let cookies = |response: &str| response.lines().filter_map(|l| l.strip_prefix("Set-Cookie: "))
            .filter_map(|c| c.split(';').next()).collect::<Vec<_>>().join("; ");
        let iphone = "Mozilla/5.0 (iPhone; CPU iPhone OS 18_0 like Mac OS X) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/18.0 Mobile/15E148 Safari/604.1";
        let android = "Mozilla/5.0 (Linux; Android 15) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0 Mobile Safari/537.36";
        let a = cookies(&exchange("POST", "/api/login", "", iphone, r#"{"pin":"123456"}"#));
        let b = cookies(&exchange("POST", "/api/login", "", android, r#"{"pin":"123456"}"#));
        let me = |cookie: &str| exchange("GET", "/api/me", cookie, iphone, "");
        assert!(me(&a).starts_with("HTTP/1.1 200") && me(&b).starts_with("HTTP/1.1 200"));
        // The Sharing page shows them without any token.
        let token_a = a.split("; ").find_map(|c| c.strip_prefix("itda=")).unwrap().to_string();
        let list = sessions();
        let entry = |agent: &str| list.as_array().unwrap().iter().rev().find(|s| s["agent"] == agent).cloned().unwrap();
        let (id_a, id_b) = (entry("iPhone · Safari")["id"].as_str().unwrap().to_string(), entry("Android · Chrome")["id"].as_str().unwrap().to_string());
        assert!(!list.to_string().contains(&token_a), "a session token reached the Sharing page");
        // A's viewer is open.
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let mut viewer = TcpStream::connect(l.local_addr().unwrap()).unwrap();
        let (served, _) = l.accept().unwrap();
        SESSION.with(|s| *s.borrow_mut() = id_a.clone());
        let live = LiveConn::track(&served, &AtomicBool::new(false)).unwrap();
        assert_eq!(sessions().as_array().unwrap().iter().find(|s| s["id"] == id_a.as_str()).unwrap()["viewing"], 1);
        assert!(revoke(Some(&id_a)));
        assert_closed(&mut viewer, "the signed-out browser's viewer stayed open");
        drop(live);
        assert!(me(&a).starts_with("HTTP/1.1 401"), "the signed-out session still works");
        assert!(me(&b).starts_with("HTTP/1.1 200"), "signing one out ended the other");
        assert!(sessions().as_array().unwrap().iter().all(|s| s["id"] != id_a.as_str()));
        // Its known-device cookie no longer makes it a returning browser: signing in again
        // gives it a new one.
        let device_a = a.split("; ").find(|c| c.starts_with(known::COOKIE)).unwrap().to_string();
        let again = cookies(&exchange("POST", "/api/login", &device_a, iphone, r#"{"pin":"123456"}"#));
        let renewed = again.split("; ").find(|c| c.starts_with(known::COOKIE)).unwrap();
        let id_of = |c: &str| c.split('=').nth(1).unwrap().split('.').next().unwrap().to_string();
        assert_ne!(id_of(renewed), id_of(&device_a), "the revoked known-device id was kept");
        let newest = sessions().as_array().unwrap().iter().rev().find(|s| s["agent"] == "iPhone · Safari").cloned().unwrap();
        assert_eq!(newest["known"], false);
        // B, a returning browser with its cookie, is still recognized.
        let device_b = b.split("; ").find(|c| c.starts_with(known::COOKIE)).unwrap().to_string();
        let back = cookies(&exchange("POST", "/api/login", &device_b, android, r#"{"pin":"123456"}"#));
        assert_eq!(id_of(back.split("; ").find(|c| c.starts_with(known::COOKIE)).unwrap()), id_of(&device_b));
        for s in sessions().as_array().unwrap().iter().filter(|s| s["agent"] == "iPhone · Safari" || s["agent"] == "Android · Chrome") {
            revoke(s["id"].as_str());
        }
        let _ = id_b;
    }

    /// The socket was shut down by the server: EOF or reset, never a read timeout.
    fn assert_closed(viewer: &mut TcpStream, why: &str) {
        use super::*;
        use std::io::Read;
        viewer.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        match viewer.read(&mut [0; 1]) {
            Ok(0) => {}
            Err(e) if !matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut) => {}
            other => panic!("{why}: {other:?}"),
        }
    }

    fn test_session(agent: &str) -> String {
        use super::*;
        new_session(false, false, None, SessionMeta { agent: agent.into(), ..Default::default() }).unwrap();
        TOKENS.lock().unwrap().iter().rev().find(|t| t.agent == agent).unwrap().id.clone()
    }

    fn socket_pair() -> (TcpStream, TcpStream) {
        use super::*;
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let client = TcpStream::connect(l.local_addr().unwrap()).unwrap();
        (client, l.accept().unwrap().0)
    }

    /// A screen opens only for a signed-in browser, and only from Itda's own page.
    #[test]
    fn a_screen_needs_the_session_and_our_own_page() {
        use super::*;
        let id = test_session("ws-gate");
        let value = TOKENS.lock().unwrap().iter().find(|t| t.id == id).unwrap().value.clone();
        let ask = |headers: &str| {
            let (mut client, server) = socket_pair();
            client.set_read_timeout(Some(Duration::from_secs(20))).unwrap();
            write!(client, "GET /ws/0000 HTTP/1.1\r\nHost: itda.example\r\n{headers}\r\n").unwrap();
            handle(server, "192.0.2.78:5000".parse().unwrap(), Some(&store::Web::default()), None, &AtomicBool::new(false)).unwrap();
            let mut got = String::new();
            let _ = std::io::Read::read_to_string(&mut client, &mut got);
            got.split(' ').nth(1).unwrap_or("").to_string()
        };
        let key = "Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n";
        let (ours, other) = ("Origin: https://itda.example\r\n", "Origin: https://elsewhere.example\r\n");
        assert_eq!(ask(&format!("{ours}{key}")), "403", "no session");
        assert_eq!(ask(&format!("Cookie: itda={value}x\r\n{ours}{key}")), "403", "a made-up session");
        assert_eq!(ask(&format!("Cookie: itda={value}\r\n{other}{key}")), "403", "another site's page");
        // (Past the gate: without the key it isn't a WebSocket request.)
        assert_eq!(ask(&format!("Cookie: itda={value}\r\n{ours}")), "400");
        revoke(Some(&id));
        assert_eq!(ask(&format!("Cookie: itda={value}\r\n{ours}{key}")), "403", "signed out");
    }

    /// A browser that signs out itself: its open viewers close too, and only its own.
    #[test]
    fn signing_out_closes_the_browsers_own_viewers() {
        use super::*;
        let (id, other) = (test_session("self-sign-out"), test_session("self-sign-out-other"));
        let track = |id: &str| {
            let (viewer, served) = socket_pair();
            SESSION.with(|s| *s.borrow_mut() = id.to_string());
            (viewer, LiveConn::track(&served, &AtomicBool::new(false)).unwrap(), served)
        };
        let (mut mine, _live, _a) = track(&id);
        let (mut theirs, _live2, _b) = track(&other);
        let value = TOKENS.lock().unwrap().iter().find(|t| t.id == id).unwrap().value.clone();
        let (mut client, server) = socket_pair();
        write!(client, "POST /api/logout HTTP/1.1\r\nHost: localhost\r\nCookie: itda={value}\r\nContent-Length: 2\r\n\r\n{{}}").unwrap();
        handle(server, "192.0.2.9:5000".parse().unwrap(), Some(&store::Web::default()), None, &AtomicBool::new(false)).unwrap();
        let mut response = String::new();
        std::io::Read::read_to_string(&mut client, &mut response).unwrap();
        assert!(response.starts_with("HTTP/1.1 200"), "{response}");
        assert_closed(&mut mine, "the signed-out browser's viewer stayed open");
        theirs.set_read_timeout(Some(Duration::from_millis(100))).unwrap();
        let still = std::io::Read::read(&mut theirs, &mut [0; 1]).unwrap_err().kind();
        assert!(matches!(still, io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut), "another browser's viewer was closed");
        revoke(Some(&other));
    }

    /// An app window left open past a browser session's 12 hours still connects again; a
    /// browser's session ends then. Another window opened meanwhile shares the first one's.
    #[test]
    fn the_apps_own_windows_stay_signed_in() {
        use super::*;
        let url = local_url("x").unwrap();
        let path = &url[url.find("/auth").unwrap()..];
        let ask = |path: &str, cookie: &str| {
            let (mut client, server) = socket_pair();
            write!(client, "GET {path} HTTP/1.1\r\nHost: localhost\r\nCookie: itda={cookie}\r\n\r\n").unwrap();
            handle(server, "127.0.0.1:5000".parse().unwrap(), None, None, &AtomicBool::new(false)).unwrap();
            let mut response = String::new();
            std::io::Read::read_to_string(&mut client, &mut response).unwrap();
            response
        };
        let first = ask(path, "none");
        let (value, rest) = first.split_once("Set-Cookie: itda=").expect("a cookie").1.split_once(';').unwrap();
        let age: u64 = rest.split_once("Max-Age=").unwrap().1.split(|c: char| !c.is_ascii_digit()).next().unwrap().parse().unwrap();
        assert!(age > 30 * 24 * 3600, "the window drops its cookie after {age} s");
        let Some(old) = Instant::now().checked_sub(SESSION_TTL + Duration::from_secs(60)) else {
            return eprintln!("skipped: this computer started less than 12 hours ago");
        };
        let browser = random_token();
        {
            let mut tokens = TOKENS.lock().unwrap();
            tokens.iter_mut().find(|t| t.value == value).unwrap().issued = old;
            insert_session(&mut tokens, false, false, SessionMeta::default());
            let t = tokens.last_mut().unwrap();
            (t.value, t.issued) = (browser.clone(), old);
        }
        assert!(ask("/api/me", value).starts_with("HTTP/1.1 200"), "the window was signed out after 12 hours");
        assert!(!ask(path, value).contains("Set-Cookie"), "one session for the app's windows");
        let req = |v: &str| Req {
            method: "GET".into(), path: "/api/me".into(), query: String::new(),
            headers: [("cookie".to_string(), format!("itda={v}"))].into(), body: Vec::new(),
        };
        assert!(!authed(&req(&browser), false, false), "a browser's session still ends");
        sign_out(value);
    }

    /// A screen on which nothing happens for longer than the sign-in may take stays connected.
    #[test]
    fn a_quiet_screen_stays_open() {
        use super::*;
        use std::io::Read;
        let ((mut device, ours), (mut browser, served)) = (socket_pair(), socket_pair());
        browser.set_read_timeout(Some(Duration::from_secs(20))).unwrap();
        ours.set_read_timeout(Some(Duration::from_millis(300))).unwrap(); // (as rfb::open leaves it, but shorter)
        let writer = ours.try_clone().unwrap();
        let raw = rfb::Raw { reader: BufReader::new(rfb::Rx(ours)), writer, width: 1, height: 1, name: String::new(), server_init: vec![7; 24], ended: None, apple: true };
        let tx = ws::Sender::new(served.try_clone().unwrap());
        let relaying = std::thread::spawn(move || relay(served, raw, tx, "quiet-screen-test", None, false, None, 0));
        // The browser's side: a whole message each way (unmasked by a zero mask).
        let mut read = |n: usize| {
            let mut head = [0u8; 2];
            browser.read_exact(&mut head).unwrap();
            assert_eq!(head, [0x82, n as u8], "a message of {n} bytes");
            let mut b = vec![0; n];
            browser.read_exact(&mut b).unwrap();
            for part in if n == 12 { vec![&b"RFB 003.008\n"[..]] } else if n == 2 { vec![&[1u8][..]] } else if n == 4 { vec![&[1u8][..]] } else { vec![] } {
                let mut m = vec![0x82, 0x80 | part.len() as u8, 0, 0, 0, 0];
                m.extend_from_slice(part);
                browser.write_all(&m).unwrap();
            }
            b
        };
        assert_eq!(read(12), b"RFB 003.889\n", "the viewer can tell a Mac's Screen Sharing");
        read(2);
        read(4);
        assert_eq!(read(24), [7; 24]);
        std::thread::sleep(Duration::from_millis(1200));
        device.write_all(b"new!!").unwrap();
        assert_eq!(read(5), b"new!!");
        drop(device);
        let _ = browser.shutdown(Shutdown::Both);
        let _ = relaying.join().unwrap();
    }

    /// Someone who asks for a page and never reads it doesn't hold the connection for good.
    #[test]
    fn an_unread_answer_is_given_up() {
        use super::*;
        let (_client, mut server) = socket_pair();
        time_limits(&server).unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        // In parts: Windows takes one write of any size into an empty socket at once.
        let part = vec![0; 1 << 20];
        std::thread::spawn(move || tx.send((0..64).any(|_| respond(&mut server, "200 OK", "text/plain", "", &part).is_err())));
        assert_eq!(rx.recv_timeout(Duration::from_secs(30)), Ok(true), "still writing to a browser that reads nothing");
    }

    /// Connections that never sign in use up their own address's places, not the listener's;
    /// a signed-in browser gives its place back, and the app's own listener has no such gate.
    #[test]
    fn unsigned_connections_are_limited_per_address() {
        use super::*;
        let stop = Arc::new(AtomicBool::new(false));
        let listen = |gate: Option<Arc<Gate>>| {
            let l = TcpListener::bind(("127.0.0.1", 0)).unwrap();
            let port = l.local_addr().unwrap().port();
            (port, serve(l, gate.is_some().then(Default::default), None, stop.clone(), gate).unwrap())
        };
        let ask = |port: u16| {
            let mut c = TcpStream::connect(("127.0.0.1", port)).unwrap();
            c.set_read_timeout(Some(Duration::from_secs(20))).unwrap();
            // (A refused connection may reset while this is written or read.)
            let _ = write!(c, "GET /icon.svg HTTP/1.1\r\nHost: localhost\r\n\r\n");
            let mut got = Vec::new();
            let _ = std::io::Read::read_to_end(&mut c, &mut got);
            got.starts_with(b"HTTP/1.1 200")
        };
        let gate = Gate::new(2, MAX_CONNECTIONS);
        let ip: IpAddr = [127, 0, 0, 1].into();
        let (web, web_thread) = listen(Some(gate.clone()));
        let (local, local_thread) = listen(None);
        let held = (gate.enter(ip).unwrap(), gate.enter(ip).unwrap());
        assert!(!ask(web), "served past the address's limit");
        assert!(ask(local), "the app's own window was turned away");
        drop(held);
        assert!(ask(web), "not served after the others left");
        // Signed in: the request no longer counts.
        UNSIGNED.with(|u| *u.borrow_mut() = gate.enter(ip));
        let id = test_session("unsigned-gate");
        let value = TOKENS.lock().unwrap().iter().find(|t| t.id == id).unwrap().value.clone();
        let (mut client, server) = socket_pair();
        write!(client, "GET /api/me HTTP/1.1\r\nHost: localhost\r\nCookie: itda={value}\r\n\r\n").unwrap();
        handle(server, "192.0.2.9:5000".parse().unwrap(), Some(&store::Web::default()), None, &AtomicBool::new(false)).unwrap();
        assert!(UNSIGNED.with(|u| u.borrow().is_none()), "a signed-in browser still takes an unsigned place");
        revoke(Some(&id));
        stop.store(true, Relaxed);
        for port in [web, local] { let _ = TcpStream::connect(("127.0.0.1", port)); }
        web_thread.join().unwrap();
        local_thread.join().unwrap();
    }

    /// A browser asks whether its own connection is still open here: a link that died quietly
    /// says nothing by itself.
    #[test]
    fn a_browser_learns_whether_its_connection_is_open() {
        use super::*;
        let id = test_session("viewing");
        let value = TOKENS.lock().unwrap().iter().find(|t| t.id == id).unwrap().value.clone();
        let viewing = |query: &str, cookie: &str| {
            let (mut client, server) = socket_pair();
            write!(client, "GET /api/me{query} HTTP/1.1\r\nHost: localhost\r\nCookie: itda={cookie}\r\n\r\n").unwrap();
            handle(server, "192.0.2.9:5000".parse().unwrap(), Some(&store::Web::default()), None, &AtomicBool::new(false)).unwrap();
            let mut got = String::new();
            std::io::Read::read_to_string(&mut client, &mut got).unwrap();
            serde_json::from_str::<serde_json::Value>(got.split_once("\r\n\r\n").unwrap().1).unwrap()["viewing"].clone()
        };
        let open = Viewing::track("silent-link-a1");
        let again = Viewing::track("silent-link-b2");
        assert_eq!(viewing("?attempt=silent-link-a1", &value), true);
        assert_eq!(viewing("?attempt=silent-link-a1", "none"), true, "a session past its 12 hours keeps its open screens");
        assert_eq!(viewing("?attempt=silent-link-c3", &value), false);
        assert!(viewing("", &value).is_null() && viewing("?attempt=", &value).is_null(), "nothing asked");
        drop(open);
        assert_eq!(viewing("?attempt=silent-link-a1", &value), false, "still said to be open");
        assert_eq!(viewing("?attempt=silent-link-b2", &value), true, "another browser's went with it");
        drop(again);
        revoke(Some(&id));
    }

    /// A viewer whose request passed the session check just before its browser was signed
    /// out registers afterwards: it is refused, not left showing the screen.
    #[test]
    fn a_viewer_registering_after_sign_out_is_refused() {
        use super::*;
        let id = test_session("race-viewer");
        let (_client, served) = socket_pair();
        SESSION.with(|s| *s.borrow_mut() = id.clone()); // the request's earlier check
        assert!(revoke(Some(&id)));
        let late = LiveConn::track(&served, &AtomicBool::new(false));
        assert_eq!(late.err().map(|e| e.kind()), Some(io::ErrorKind::PermissionDenied));
        assert!(LIVE.lock().unwrap().iter().all(|(_, session, _)| *session != id));
    }

    /// A sign-in that checked the right PIN with a browser's known-device cookie just as that
    /// browser was signed out doesn't get the revoked id back.
    #[test]
    fn a_sign_in_racing_a_sign_out_does_not_reissue_the_revoked_device() {
        use super::*;
        let devices = known::Devices::new(&[7; 32]);
        let first = issue_session(false, None, "192.0.2.5".into(), "race-device".into(), None, Some((&devices, 1_000))).unwrap();
        let token = TOKENS.lock().unwrap().iter().rev().find(|t| t.agent == "race-device").map(|t| (t.id.clone(), t.device.unwrap())).unwrap();
        assert!(first.contains(known::COOKIE));
        // The second sign-in validated its cookie (token.1) and its PIN; then the sign-out lands.
        assert!(revoke(Some(&token.0)));
        issue_session(false, None, "192.0.2.5".into(), "race-device-again".into(), Some(token.1), Some((&devices, 1_001))).unwrap();
        let again = TOKENS.lock().unwrap().iter().rev().find(|t| t.agent == "race-device-again").map(|t| (t.id.clone(), t.known, t.device)).unwrap();
        assert!(!again.1 && again.2.is_some() && again.2 != Some(token.1), "the revoked known-device id was issued again");
        revoke(Some(&again.0));
    }

    /// A viewer still open after its session's 12 hours is listed and can be signed out, one
    /// by one or all together; the expired session no longer signs anything in.
    #[test]
    fn viewers_outliving_their_session_can_still_be_signed_out() {
        use super::*;
        // (Signing out all is the same lookup without the id filter; not run here, where it
        // would sign out other tests' browsers.)
        for all in [false] {
            let agent = "expired-one";
            let id = test_session(agent);
            let (mut viewer, served) = socket_pair();
            SESSION.with(|s| *s.borrow_mut() = id.clone());
            let _live = LiveConn::track(&served, &AtomicBool::new(false)).unwrap();
            let token = {
                let mut tokens = TOKENS.lock().unwrap();
                let t = tokens.iter_mut().find(|t| t.id == id).unwrap();
                t.issued = Instant::now() - SESSION_TTL - Duration::from_secs(1);
                t.value.clone()
            };
            let req = Req { method: "GET".into(), path: "/api/me".into(), query: String::new(),
                headers: [("cookie".to_string(), format!("itda={token}"))].into(), body: Vec::new() };
            assert!(session_of(&req, false, false).is_none(), "an expired session still signs in");
            let listed = sessions();
            let entry = listed.as_array().unwrap().iter().find(|s| s["id"] == id.as_str()).cloned().expect("expired viewer not listed");
            assert_eq!((entry["expired"].clone(), entry["viewing"].clone()), (json!(true), json!(1)));
            let _ = all;
            assert!(revoke(Some(&id)));
            assert_closed(&mut viewer, "an expired session's viewer stayed open");
        }
    }

    #[test]
    fn coarse_browser_names_say_no_more_than_the_kind() {
        assert_eq!(super::coarse_agent("Mozilla/5.0 (Macintosh; Intel Mac OS X 14_0) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/18.0 Safari/605.1.15"), "Mac · Safari");
        assert_eq!(super::coarse_agent("Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0 Safari/537.36 Edg/131.0"), "Windows · Edge");
        assert_eq!(super::coarse_agent("Mozilla/5.0 (iPad; CPU OS 18_0 like Mac OS X) AppleWebKit/605.1.15 (KHTML, like Gecko) CriOS/131.0 Mobile/15E148 Safari/604.1"), "iPad · Chrome");
        assert_eq!(super::coarse_agent(""), "");
    }

    #[test]
    fn known_device_cookie_does_not_authenticate_a_browser() {
        use super::*;
        let policy = store::Web::default();
        let credentials = WebCredentials {
            pin: zeroize::Zeroizing::new("123456".into()),
            known_devices: Some(known::Devices::new(&[41; 32])),
        };
        let exchange = |method: &str, path: &str, cookie: &str, body: &str| {
            let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
            let mut client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
            client.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
            write!(client, "{method} {path} HTTP/1.1\r\nHost: localhost\r\nCookie: {cookie}\r\nContent-Length: {}\r\n\r\n{body}", body.len()).unwrap();
            let (server, peer) = listener.accept().unwrap();
            handle(server, peer, Some(&policy), Some(&credentials), &AtomicBool::new(false)).unwrap();
            let mut response = String::new();
            client.read_to_string(&mut response).unwrap();
            response
        };
        let response = exchange("POST", "/api/login", "", r#"{"pin":"123456"}"#);
        assert!(response.starts_with("HTTP/1.1 200"));
        let cookies: Vec<_> = response.lines().filter_map(|line| line.strip_prefix("Set-Cookie: "))
            .filter_map(|cookie| cookie.split(';').next()).collect();
        assert_eq!(cookies.len(), 2);
        let device = cookies.iter().find(|cookie| cookie.starts_with("itda_known_device=")).unwrap();
        assert!(exchange("GET", "/api/me", device, "").starts_with("HTTP/1.1 401"));
        let wrong = exchange("POST", "/api/login", device, r#"{"pin":"654321"}"#);
        assert!(wrong.starts_with("HTTP/1.1 401"));
        assert!(!wrong.contains("Set-Cookie"));
        let login = exchange("POST", "/api/login", device, r#"{"pin":"123456"}"#);
        assert!(login.starts_with("HTTP/1.1 200"));
    }

    /// The wrong PIN that starts a pause says how long it is. (With a known device's cookie, so
    /// this doesn't use up the address and the shared budget other tests sign in with.)
    #[test]
    fn the_wrong_pin_that_starts_a_pause_says_so() {
        use super::*;
        let policy = store::Web::default();
        let credentials = WebCredentials {
            pin: zeroize::Zeroizing::new("123456".into()),
            known_devices: Some(known::Devices::new(&[43; 32])),
        };
        let login = |cookie: &str, pin: &str| {
            let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
            let mut client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
            client.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
            let body = json!({ "pin": pin }).to_string();
            write!(client, "POST /api/login HTTP/1.1\r\nHost: localhost\r\nCookie: {cookie}\r\nContent-Length: {}\r\n\r\n{body}", body.len()).unwrap();
            let (server, peer) = listener.accept().unwrap();
            handle(server, peer, Some(&policy), Some(&credentials), &AtomicBool::new(false)).unwrap();
            let mut response = String::new();
            client.read_to_string(&mut response).unwrap();
            response
        };
        let first = login("", "123456");
        let device = first.lines().filter_map(|line| line.strip_prefix("Set-Cookie: "))
            .filter_map(|cookie| cookie.split(';').next())
            .find(|cookie| cookie.starts_with("itda_known_device=")).unwrap().to_string();
        let after = |response: &str| {
            let body: serde_json::Value = serde_json::from_str(response.split("\r\n\r\n").nth(1).unwrap()).unwrap();
            body["retry_after"].as_u64()
        };
        for n in 1..=5 {
            let wrong = login(&device, "654321");
            assert!(wrong.starts_with("HTTP/1.1 401"), "try {n}: {wrong}");
            assert_eq!(after(&wrong), (n == 5).then_some(60), "try {n}");
        }
        let locked = login(&device, "123456");
        assert!(locked.starts_with("HTTP/1.1 429"), "{locked}");
        assert!(after(&locked).is_some_and(|s| (1..=60).contains(&s)));
    }

    #[test]
    fn web_device_limit_covers_connections_previews_and_diagnostics() {
        use super::*;
        let web = store::Web { restrict_devices: true, allowed_hosts: vec!["abc".into()], ..Default::default() };
        for endpoint in ["/ws", "/api/mode", "/api/hp-ready", "/thumb"] {
            let suffix = if endpoint == "/thumb" { ".png" } else { "" };
            for (id, allowed) in [("abc", true), ("def", false), (THIS_PC, false)] {
                let path = format!("{endpoint}/{id}{suffix}");
                assert_eq!(web_device_path(&path), Some(id));
                assert_eq!(web_device_allowed(Some(&web), id), allowed);
                assert!(web_device_allowed(None, id));
            }
        }
    }

    #[test]
    fn restricted_gateway_refuses_unlisted_devices_and_address_book_operations() {
        use super::*;
        let policy = store::Web { restrict_devices: true, ..Default::default() };
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let cookie = new_session(false, false, None, SessionMeta::default()).unwrap();
        let cookie = cookie.strip_prefix("Set-Cookie: ").unwrap().split(';').next().unwrap();
        for (method, path) in [
            ("GET", "/ws/abc"),
            ("GET", "/thumb/abc.png"),
            ("GET", "/api/mode/abc"),
            ("GET", "/api/hp-ready/abc"),
            ("GET", "/api/accounts"),
            ("GET", "/api/nearby"),
            ("POST", "/api/edit"),
        ] {
            let mut client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
            client.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
            write!(client, "{method} {path} HTTP/1.1\r\nHost: localhost\r\nCookie: {cookie}\r\n\r\n").unwrap();
            let (server, peer) = listener.accept().unwrap();
            handle(server, peer, Some(&policy), None, &AtomicBool::new(false)).unwrap();
            let mut response = String::new();
            client.read_to_string(&mut response).unwrap();
            assert!(response.starts_with("HTTP/1.1 403"), "{method} {path}: {response}");
        }
    }

    #[test]
    fn rdp_authentication_requires_a_matching_existing_or_confirmed_key() {
        use super::*;
        fn unexpected_pin(_: &str) -> io::Result<()> { panic!("must not save this key") }
        let confirmation = check_rdp_key(None, "observed", RdpTrust::CanConfirm(None), unexpected_pin).unwrap_err();
        assert_eq!(crate::rfb::classify(&confirmation), "rdp_confirm_key");
        assert_eq!(confirmation.to_string(), "observed");
        assert!(check_rdp_key(None, "other", RdpTrust::CanConfirm(Some("approved")), unexpected_pin).is_err());
        assert!(check_rdp_key(None, "approved", RdpTrust::KnownOnly, unexpected_pin).is_err());
        assert!(check_rdp_key(Some("old"), "new", RdpTrust::CanConfirm(Some("new")), unexpected_pin).is_err());
        assert!(check_rdp_key(Some("old"), "old", RdpTrust::KnownOnly, unexpected_pin).is_ok());
        let mut pinned = false;
        check_rdp_key(None, "approved", RdpTrust::CanConfirm(Some("approved")), |key| {
            pinned = key == "approved";
            Ok(())
        }).unwrap();
        assert!(pinned);
        assert!(check_rdp_key(None, "approved", RdpTrust::CanConfirm(Some("approved")), |_| {
            Err(io::Error::other("disk fixture unavailable"))
        }).is_err());
    }

    /// A remote viewer's socket leaves LIVE when its connection ends; stop still closes the
    /// ones open.
    #[test]
    fn live_entry_leaves_with_its_connection() {
        use std::net::{TcpListener, TcpStream};
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let _a = TcpStream::connect(l.local_addr().unwrap()).unwrap();
        let (c, _) = l.accept().unwrap();
        let has = |t: u64| super::LIVE.lock().unwrap().iter().any(|(x, _, _)| *x == t);
        super::new_session(false, false, None, super::SessionMeta { agent: "live-entry-test".into(), ..Default::default() }).unwrap();
        let id = super::TOKENS.lock().unwrap().iter().rev().find(|t| t.agent == "live-entry-test").unwrap().id.clone();
        super::SESSION.with(|s| *s.borrow_mut() = id.clone());
        let live = super::LiveConn::track(&c, &super::AtomicBool::new(false)).unwrap();
        let ticket = live.0;
        assert!(has(ticket));
        drop(live);
        assert!(!has(ticket), "entry outlived its connection");
        super::revoke(Some(&id));
    }

    #[test]
    fn a_device_ended_session_says_locked_only_when_the_mac_refuses_for_its_lock() {
        use super::{device_closed, LOCKED_CLOSE};
        assert_eq!(device_closed(None).0, 1000, "an ordinary drop (Screen Sharing, or an unlocked Mac's end)");
        for u in [super::Unavailable::Locked, super::Unavailable::OtherUser] {
            let (code, why) = device_closed(Some(u));
            assert_eq!(code, LOCKED_CLOSE);
            // A WebSocket close reason carries at most 123 bytes; ws::Sender::close cuts at 120.
            assert!(why.len() <= 120, "close reason cut short: {} bytes", why.len());
        }
    }

    /// The lock answer the gateway matches is the one the Mac's sharing gives.
    #[test]
    fn locked_refusals_are_recognised() {
        // (As rfb::open gives them: a refusal with the Mac's reason, not a wrong password.)
        let refused = crate::rfb::denied(crate::hp_upgrade::SCREEN_LOCKED);
        assert_eq!(super::unavailable(&refused), Some(super::Unavailable::Locked));
        assert!(!crate::rfb::auth_failed(&refused));
        let taken = crate::rfb::denied(crate::hp_upgrade::OTHER_USER);
        assert_eq!(super::unavailable(&taken), Some(super::Unavailable::OtherUser));
        assert_eq!(super::other_user_name(&taken), None, "an older Mac names nobody");
        let named = crate::rfb::denied(format!("{} (june)", crate::hp_upgrade::OTHER_USER));
        assert_eq!(super::unavailable(&named), Some(super::Unavailable::OtherUser));
        assert_eq!(super::other_user_name(&named).as_deref(), Some("june"));
        assert!(!crate::rfb::auth_failed(&taken));
        // A wrong password whose reason happened to quote one is still recognised as the lock.
        let wrapped = crate::rfb::kinded(std::io::ErrorKind::PermissionDenied, "auth", tr!("rfb.authFailed", reason = crate::hp_upgrade::SCREEN_LOCKED));
        assert_eq!(super::unavailable(&wrapped), Some(super::Unavailable::Locked));
        assert!(!super::locked_refusal(&std::io::Error::other("원격 Mac의 Itda 고성능 공유에 연결하지 못했습니다")));
    }

    /// A kept Screen Sharing session belongs to its device: it lasts while any connection to
    /// it does (a second viewer, a reconnect the other way, one still starting), ends a moment
    /// after the last one, and another device's is its own.
    #[test]
    fn kept_screen_sharing_lasts_while_the_device_has_a_connection() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;
        let linger = super::LOCKED_FALLBACK_LINGER;
        let ended = Arc::new(AtomicUsize::new(0));
        let end = |n: usize| { let e = ended.clone(); Box::new(move || { e.fetch_add(n, Ordering::SeqCst); }) as Box<dyn FnOnce() + Send> };
        let wait = || std::thread::sleep(linger * 2);
        let now = || ended.load(Ordering::SeqCst);
        // (Timer threads may run late on a busy machine: wait for an end, don't assume it.)
        let ends_to = |n: usize| {
            let until = std::time::Instant::now() + linger * 20;
            while now() != n && std::time::Instant::now() < until {
                std::thread::sleep(linger / 10);
            }
            assert_eq!(now(), n);
        };
        // Screen Sharing for the locked Mac; a second viewer (high-performance) joins.
        let fallback = super::Conn::begin("dev-mac");
        let second = super::Conn::begin("dev-mac");
        super::keep_unlocked("dev-mac", end(1));
        let other = super::Conn::begin("other-mac");
        super::keep_unlocked("other-mac", end(100));
        drop(fallback);
        wait();
        assert_eq!(now(), 0, "ended while another viewer of that Mac was still connected");
        assert!(super::keeps_unlocked("dev-mac"));
        // The last one goes, and a replacement comes back in time (e.g. still starting up).
        drop(second);
        let back = super::Conn::begin("dev-mac");
        wait();
        assert_eq!(now(), 0, "ended under a connection that came back in time");
        // A reconnect that drops again soon gets the full time again, not what was left of the
        // first wait.
        drop(back);
        std::thread::sleep(linger / 2);
        let brief = super::Conn::begin("dev-mac");
        drop(brief);
        std::thread::sleep(linger * 7 / 10);
        assert_eq!(now(), 0, "ended on the earlier connection's timer");
        let back = super::Conn::begin("dev-mac");
        // Gone for good: it ends a moment later, once; the other Mac's stays.
        drop(back);
        assert_eq!(now(), 0, "ended at once, with no time to come back");
        ends_to(1);
        assert!(!super::keeps_unlocked("dev-mac"));
        drop(other);
        ends_to(101);
    }

    /// A window that stays open through lock after lock keeps only what may still hold an
    /// unlock: once a high-performance session (so the Mac was unlocked when it began) ends
    /// because it locked, what was kept before that session began ends; what was kept after
    /// (a second viewer, perhaps unlocking it now) stays, and nothing ends before that's known.
    #[test]
    fn kept_screen_sharing_does_not_pile_up_across_locks() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;
        let ended = Arc::new(AtomicUsize::new(0));
        let end = |n: usize| { let e = ended.clone(); Box::new(move || { e.fetch_add(n, Ordering::SeqCst); }) as Box<dyn FnOnce() + Send> };
        let now = || ended.load(Ordering::SeqCst);
        // Locked: Screen Sharing, unlocked through it, switched to high-performance (kept).
        let first = super::Conn::begin("cycle-mac");
        super::keep_unlocked("cycle-mac", end(1));
        let hp = super::Conn::begin("cycle-mac");
        drop(first);
        // A second window's Screen Sharing, kept while high-performance is on.
        let other = super::Conn::begin("cycle-mac");
        super::keep_unlocked("cycle-mac", end(10));
        drop(other);
        assert_eq!(now(), 0, "ended before the Mac was known to have locked again");
        // High-performance ends: the Mac locked.
        super::relocked_since("cycle-mac", hp.1);
        assert_eq!(now(), 1, "the session kept before the high-performance one began should end, and only it");
        drop(hp);
        assert!(super::keeps_unlocked("cycle-mac"));
        let until = std::time::Instant::now() + super::LOCKED_FALLBACK_LINGER * 20;
        while now() != 11 && std::time::Instant::now() < until {
            std::thread::sleep(super::LOCKED_FALLBACK_LINGER / 10);
        }
        assert_eq!(now(), 11);
    }

    #[test]
    fn login_source_prefers_tailnet_identity_only_from_loopback() {
        let req = |headers: &[(&str, &str)]| super::Req {
            method: "POST".into(),
            path: "/api/login".into(),
            query: String::new(),
            headers: headers.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect(),
            body: Vec::new(),
        };
        let lan: std::net::SocketAddr = "192.0.2.9:5000".parse().unwrap();
        let local: std::net::SocketAddr = "127.0.0.1:5000".parse().unwrap();
        let xff = ("x-forwarded-for", "192.0.2.8, 100.64.1.2");
        let user = ("tailscale-user-login", "member@example.test");
        assert_eq!(super::source(&req(&[xff, user]), lan), lan.ip().into());
        assert_eq!(super::source(&req(&[xff, user]), local), super::pin::Source::Tailnet("member@example.test".into()));
        assert_eq!(super::source(&req(&[xff]), local), "100.64.1.2".parse::<std::net::IpAddr>().unwrap().into());
        assert_eq!(super::source(&req(&[("x-forwarded-for", "100.64.1.2, invalid")]), local), local.ip().into());
        assert_eq!(super::source(&req(&[]), local), local.ip().into());
    }

    #[test]
    fn proxy_prefixes_do_not_bypass_source_backoff() {
        use super::{pin, source, Req};
        let now = std::time::Instant::now();
        let mut limiter = pin::Limiter::new(now);
        let peer = "127.0.0.1:5000".parse().unwrap();
        let mut verified = 0;
        for n in 1..=12 {
            let req = Req {
                method: "POST".into(),
                path: "/api/login".into(),
                query: String::new(),
                headers: [("x-forwarded-for".into(), format!("192.0.2.{n}, 100.64.1.2"))].into(),
                body: Vec::new(),
            };
            let decision = limiter.check(now, source(&req, peer), || {
                verified += 1;
                false
            });
            if n > 5 {
                assert!(matches!(decision, pin::Decision::RetryAfter(_)));
            }
        }
        assert_eq!(verified, 5);
    }

    #[test]
    fn request_heads_are_bounded() {
        use std::io::Write;
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = l.local_addr().unwrap();
        let send = |bytes: Vec<u8>| {
            let mut c = std::net::TcpStream::connect(addr).unwrap();
            std::thread::spawn(move || { let _ = c.write_all(&bytes); std::thread::sleep(std::time::Duration::from_millis(200)); });
            let (s, _) = l.accept().unwrap();
            super::read_req(&mut std::io::BufReader::new(s))
        };
        let ok = send(b"GET /x?a=1 HTTP/1.1\r\nHost: h\r\n\r\n".to_vec()).unwrap();
        assert_eq!((ok.path.as_str(), ok.query.as_str()), ("/x", "a=1"));
        // A line without an end, longer than MAX_LINE: refused, not buffered without limit.
        let mut long = b"GET /".to_vec();
        long.resize(super::MAX_LINE as usize * 4, b'a');
        assert!(send(long).is_err());
        let mut header = b"GET / HTTP/1.1\r\nX: ".to_vec();
        header.resize(super::MAX_LINE as usize * 2, b'b');
        assert!(send(header).is_err());
        // A byte at a time stays under every per-read timeout but not the whole-head deadline.
        // (Timing only bounds the failure: a slow CI machine must not fail a passing case.)
        let mut c = std::net::TcpStream::connect(addr).unwrap();
        let drip = std::thread::spawn(move || {
            for _ in 0..400 {
                if c.write_all(b"a").is_err() { break; }
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
        });
        let (s, _) = l.accept().unwrap();
        let t = std::time::Instant::now();
        let r = super::read_req(&mut std::io::BufReader::new(s));
        assert!(r.is_err() && t.elapsed() < super::REQUEST_TIME * 3, "slow head allowed for {:?} (the drip lasts 8 s)", t.elapsed());
        let _ = drip.join();
    }

    use super::*;

    #[test]
    fn closing_native_owner_stops_both_streams() {
        fn pair() -> (TcpStream, TcpStream) {
            let l=TcpListener::bind(("127.0.0.1",0)).unwrap();
            let a=TcpStream::connect(l.local_addr().unwrap()).unwrap();
            let b=l.accept().unwrap().0;
            b.set_read_timeout(Some(Duration::from_millis(100))).unwrap();(a,b)
        }
        use std::net::TcpListener;
        let (client,mut browser)=pair();let (remote,mut server)=pair();
        let (unrelated,mut other)=pair();let (unrelated_remote,_)=pair();
        let _guard=LocalRelay::track("native-close-test",&client,&remote).unwrap();
        let _other=LocalRelay::track("unrelated-close-test",&unrelated,&unrelated_remote).unwrap();
        close_local("native-close-test");
        let mut byte=[0];assert_eq!(browser.read(&mut byte).unwrap(),0);assert_eq!(server.read(&mut byte).unwrap(),0);
        assert!(matches!(other.read(&mut byte).unwrap_err().kind(),io::ErrorKind::WouldBlock|io::ErrorKind::TimedOut));
    }
    #[test]
    fn constant_time_eq() {
        assert!(eq_ct(b"123456", b"123456"));
        assert!(!eq_ct(b"123456", b"123457"));
        assert!(!eq_ct(b"12345", b"123456"));
    }

    fn get(inm: Option<&str>) -> String {
        let mut headers = HashMap::new();
        if let Some(v) = inm {
            headers.insert("if-none-match".to_string(), v.to_string());
        }
        let req = Req { method: "GET".into(), path: "/novnc.min.js".into(), query: String::new(), headers, body: Vec::new() };
        let mut out = Vec::new();
        asset(&mut out, &req, "text/javascript", NOVNC.as_bytes()).unwrap();
        String::from_utf8(out).unwrap()
    }

    #[test]
    fn conditional_get() {
        let full = get(None);
        assert!(full.starts_with("HTTP/1.1 200 OK\r\n") && full.ends_with(NOVNC));
        let len = format!("Content-Length: {}\r\n", NOVNC.len());
        assert!(full.contains(&len));
        let tag = full.lines().find_map(|l| l.strip_prefix("ETag: ")).unwrap().to_string();
        assert_eq!(tag, etag(NOVNC.as_bytes()), "cached tag is stable");
        for inm in [tag.clone(), format!("W/{tag}"), format!("\"x\", {tag}"), "*".into()] {
            let r = get(Some(&inm));
            assert!(r.starts_with("HTTP/1.1 304 Not Modified\r\n"), "{inm}");
            assert!(r.contains(&len), "304 carries the 200's Content-Length");
            assert!(r.ends_with("\r\n\r\n"), "and no body");
        }
        assert!(get(Some("\"stale\"")).starts_with("HTTP/1.1 200 OK"));
    }
}
