//! The VNC server behind "Share this PC" (Windows) and Itda's high-performance sharing on a
//! Mac: authentication, the viewer protocol and the update pump, shared by both. What a
//! platform provides — the screen capture, input injection, clipboard, the "allow?" prompt,
//! the display list and an optional hardware video encoder — lives in `platform` (share.rs on
//! Windows, host_mac.rs on macOS) under the same names.
//!
//! Updates are ZRLE (tiles diffed against the viewer's last frame), or H.264 (RFB encoding 50)
//! for viewers that ask for it when the platform has an encoder: the whole screen as one video
//! rectangle while it changes, then a lossless ZRLE repaint of what changed once it stands
//! still (4:2:0 video blurs text and colour edges). A change of a few tiles (a caret, a
//! clock) goes out losslessly instead and doesn't count as motion. Viewers that can scale video up
//! (ENC_ITDA_SCALED_VIDEO) get it at a size the bitrate can fill (vscale.rs).
//!
//! Viewers that ask for a cursor pseudo-encoding (VMware's alpha cursor, or RFB Cursor) draw
//! the pointer themselves: they get its shape when it changes, and the picture without it
//! while the pointer is where they put it, so moving it sends no pixels. When someone else
//! moves it, or for view-only viewers and those that can't draw it, it's drawn in (Windows
//! with GDI; macOS captures without it and draws it into a copy of the picture).
//!
//! Viewers that ask for QEMU Audio (pseudo-encoding -259) and enable it hear this machine's
//! sound output (audio.rs): raw PCM between updates, never waiting for them or holding them up.

use crate::demand::{self, Demand};
use crate::enc::{ext_desktop_size, is_view_hint, screens_in, view_scale_of, Encoder, PixelFormat, Screen, Update, ENC_CURSOR, ENC_EXT_DESKTOP_SIZE, ENC_H264, ENC_ITDA_BACKGROUND, ENC_ITDA_SCALED_VIDEO, ENC_ITDA_WIN_KEY, ENC_VMWARE_CURSOR, ENC_ZRLE, BACKGROUND_FRAME};
use crate::outbox::Outbox;
use crate::prelogin::{Gate, Place};
use crate::region::{Plan, Rect, Region};
use crate::rfb::{clip_msg, clip_provide, clip_text, vnc_response, CLIP_CAPS, CLIP_MAX, CLIP_NOTIFY, CLIP_PEEK, CLIP_PROVIDE, CLIP_REQUEST, CLIP_TEXT, ENC_EXT_CLIPBOARD, PIXEL_FORMAT};
use std::io::{self, BufReader, Read, Write};
use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::mpsc::{channel, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

#[cfg(windows)]
pub(crate) use crate::share as platform;
#[cfg(target_os = "macos")]
pub(crate) use crate::host_mac as platform;

#[derive(Clone, Debug)]
pub struct Config {
    pub port: u16,
    pub password: String,
    /// Ask the person at this PC before each viewer gets in.
    pub ask: bool,
    /// ...but not viewers on this network or this tailnet (see `near`).
    pub trust_near: bool,
    /// A Mac's ⌘ (Super) acts as Ctrl here, so ⌘C/⌘V copy and paste.
    pub cmd_as_ctrl: bool,
    pub view_only: bool,
    /// Listen on this machine only (reached through an SSH tunnel), not the network.
    pub local_only: bool,
}

/// The pointer as the platform sees it: its cursor (an id, 0 when hidden) and where it is in
/// desktop coordinates.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) struct Pointer {
    pub(crate) shape: usize,
    pub(crate) x: i32,
    pub(crate) y: i32,
}

/// Where this viewer last put the pointer (framebuffer coordinates) and when.
type Steer = Arc<Mutex<Option<(u16, u16, Instant)>>>;

/// QEMU's Pointer Motion Change pseudo-encoding. A viewer that asks for it is told, once, that
/// this server takes relative movement (the rectangle's y is ITDA_MARK, which QEMU never
/// sends), and then whether the pointer is hidden on this machine (x = 0: a game wants relative
/// movement) or shown (x = 1).
pub(crate) const ENC_POINTER_MOTION: i32 = -257;
const ITDA_MARK: u16 = 0x4954;
/// Itda's relative pointer message (viewer → server), sent only after that announcement:
/// button mask, then dx and dy as big-endian i16.
const MSG_RELATIVE_POINTER: u8 = 0xEA;
/// How long the pointer must stay hidden before the viewer hears of it.
const HIDDEN_FOR: Duration = Duration::from_millis(1500);

/// The Pointer Motion Change rectangle saying whether the pointer is hidden here.
fn pointer_motion(out: &mut Vec<u8>, hidden: bool) {
    for v in [u16::from(!hidden), ITDA_MARK, 0, 0] {
        out.extend_from_slice(&v.to_be_bytes());
    }
    out.extend_from_slice(&ENC_POINTER_MOTION.to_be_bytes());
}

/// How long after its own move the pointer counts as the viewer's even if it isn't there
/// yet (input is applied asynchronously).
const STEER_GRACE: Duration = Duration::from_millis(250);

/// Is the viewer the one moving the pointer, now at (x, y) in the framebuffer? Then the
/// viewer's own pointer shows it; otherwise (someone at this PC, another viewer) it's drawn in.
fn steering(steer: Option<(u16, u16, Instant)>, x: i32, y: i32, now: Instant) -> bool {
    steer.is_some_and(|(vx, vy, at)| now.duration_since(at) < STEER_GRACE || ((vx as i32 - x).abs() <= 1 && (vy as i32 - y).abs() <= 1))
}

struct Running {
    port: u16,
    cfg: Arc<Config>,
    stop: Arc<AtomicBool>,
    thread: std::thread::JoinHandle<()>,
    mdns: Option<crate::mdns::Registration>,
}

#[derive(Clone, serde::Serialize)]
pub struct Viewer {
    pub peer: String,
    pub since: u64,
}

static RUNNING: Mutex<Option<Running>> = Mutex::new(None);
static VIEWERS: Mutex<Vec<(u64, Viewer, TcpStream)>> = Mutex::new(Vec::new());
/// Called (on a worker thread) when viewers come or go; the home turns it into a message.
pub static ON_CHANGE: OnceLock<fn()> = OnceLock::new();

fn changed() {
    if let Some(f) = ON_CHANGE.get() {
        f();
    }
}

pub fn running() -> Option<u16> {
    RUNNING.lock().unwrap().as_ref().map(|r| r.port)
}

pub fn viewers() -> Vec<Viewer> {
    VIEWERS.lock().unwrap().iter().map(|(_, v, _)| v.clone()).collect()
}

pub fn kick_all() {
    for (_, _, s) in VIEWERS.lock().unwrap().iter() {
        let _ = s.shutdown(Shutdown::Both);
    }
}

pub fn start(cfg: Config) -> io::Result<()> {
    stop();
    let l = TcpListener::bind((if cfg.local_only { "127.0.0.1" } else { "0.0.0.0" }, cfg.port)).map_err(|e| crate::gateway::port_error(cfg.port, e))?;
    let stop = Arc::new(AtomicBool::new(false));
    let flag = stop.clone();
    let cfg = Arc::new(cfg);
    let port = l.local_addr()?.port(); // the real one, also when cfg.port is 0
    let c2 = cfg.clone();
    // Blocking accept, so a viewer is served at once; `stop()` wakes it with a connect.
    let gate = Gate::new(MAX_UNSIGNED_PEER, MAX_UNSIGNED);
    let thread = std::thread::spawn(move || {
        while !flag.load(Relaxed) {
            match l.accept() {
                Ok(_) if flag.load(Relaxed) => break,
                Ok((s, peer)) => {
                    let Some(place) = gate.enter(peer.ip()) else { continue };
                    let (cfg, flag) = (c2.clone(), flag.clone());
                    // (No thread to be had ends this connection, not the app.)
                    let started = std::thread::Builder::new().spawn(move || {
                        let _pool = crate::pool::Pool::new();
                        if let Err(e) = serve(s, peer, &cfg, &flag, Some(place)) {
                            crate::log!("share {peer}: {e}");
                        }
                    });
                    if let Err(e) = started {
                        crate::log!("share {peer}: {e}");
                    }
                }
                Err(e) => {
                    crate::log!("share accept: {e}");
                    std::thread::sleep(Duration::from_millis(500));
                }
            }
        }
    });
    let mdns = if cfg.local_only { None } else { crate::mdns::register("_rfb._tcp", port, platform::MDNS_TXT) };
    crate::log!("sharing this {} on port {port} (bonjour {})", platform::KIND, mdns.is_some());
    *RUNNING.lock().unwrap() = Some(Running { port, cfg, stop, thread, mdns });
    Ok(())
}

/// The web viewer's way in to this PC: the person already signed in with the web PIN, so
/// there's no on-screen prompt. Still a normal VNC login, over a private loopback socket.
/// `peer` is the browser (shown in the viewer list).
pub fn open_local(peer: SocketAddr) -> io::Result<crate::rfb::Raw> {
    let (cfg, stop) = {
        let r = RUNNING.lock().unwrap();
        let r = r.as_ref().ok_or_else(|| io::Error::new(io::ErrorKind::ConnectionRefused, tr!("pcshare.off")))?;
        (Config { ask: false, ..(*r.cfg).clone() }, r.stop.clone())
    };
    let l = TcpListener::bind(("127.0.0.1", 0))?;
    let addr = l.local_addr()?;
    let pass = cfg.password.clone();
    std::thread::spawn(move || {
        if let Ok((s, _)) = l.accept() {
            let _pool = crate::pool::Pool::new();
            if let Err(e) = serve(s, peer, &cfg, &stop, None) {
                crate::log!("share {peer} (web): {e}");
            }
        }
    });
    crate::rfb::open(&addr.to_string(), &crate::rfb::Creds { user: String::new(), pass })
}

pub fn stop() {
    let r = RUNNING.lock().unwrap().take();
    if let Some(r) = r {
        r.stop.store(true, Relaxed);
        // Wake the blocked accept; if that fails the thread can't be joined, so leave it.
        let woke = TcpStream::connect_timeout(&SocketAddr::from(([127, 0, 0, 1], r.port)), Duration::from_secs(1));
        match woke {
            Ok(_) => {
                let _ = r.thread.join();
            }
            Err(e) => crate::log!("share stop: accept not woken: {e}"),
        }
        drop(r.mdns);
        kick_all();
        crate::log!("sharing stopped");
    }
}

// ---------------------------------------------------------------- one viewer

enum Msg {
    Format(PixelFormat),
    Encodings(Vec<i32>),
    Request { incremental: bool },
    /// A non-incremental request for a small area only (see `request`).
    Refresh { x: usize, y: usize, w: usize, h: usize },
    /// EnableContinuousUpdates, Fence.
    Ext(demand::Ext),
    /// SetDesktopSize: this PC's displays can't be resized from here; it gets an answer.
    Resize,
    /// The capture has a new frame (macOS): wakes the pump to send it right away.
    Frame,
    /// The viewer's connection was closed (the frame waker keeps the channel open).
    Gone,
    /// A reply from the reader (extended clipboard), sent as is.
    Send(Vec<u8>),
    /// The viewer's QEMU Audio request.
    Audio(crate::audio::Op),
    /// Captured sound is waiting for this viewer (at most one waits in the channel).
    Sound,
}

// ---------------------------------------------------------------- extended clipboard
// (Messages and text: rfb.rs, shared with the RDP bridge.)

/// Another program has this machine's clipboard open (Windows lets one at a time): what's in
/// it can't be read now, which isn't the same as having no text.
#[derive(Debug, PartialEq)]
#[cfg_attr(target_os = "macos", allow(dead_code))] // (no such lock on macOS)
pub(crate) struct ClipBusy;

/// The text to offer the viewer when the clipboard changed since `seen`. A change that can't
/// be read yet stays unseen, so the next look tries again.
fn clip_changed(seen: &mut u64, seq: u64, get: impl FnOnce() -> Result<Option<String>, ClipBusy>) -> Option<String> {
    if seq == *seen {
        return None;
    }
    let text = get().ok()?;
    *seen = seq;
    text
}

/// The viewer's extended clipboard message: the reply to send, if any.
fn on_clip(p: &[u8], view_only: bool) -> Option<Vec<u8>> {
    let flags = u32::from_be_bytes(p.get(..4)?.try_into().ok()?);
    if flags & CLIP_CAPS != 0 {
        None // its capabilities: nothing to answer
    } else if flags & CLIP_REQUEST != 0 && flags & CLIP_TEXT != 0 {
        // (No answer when it can't be read: an empty one would say it has no text.)
        if view_only { None } else { platform::clipboard_get().ok().map(|t| clip_provide(&t.unwrap_or_default())) }
    } else if flags & CLIP_PEEK != 0 {
        Some(clip_msg(CLIP_NOTIFY | if view_only { 0 } else { CLIP_TEXT }, &[]))
    } else if flags & CLIP_NOTIFY != 0 {
        // It has new text: fetch it (unless this viewer may only watch).
        (flags & CLIP_TEXT != 0 && !view_only).then(|| clip_msg(CLIP_REQUEST | CLIP_TEXT, &[]))
    } else if flags & CLIP_PROVIDE != 0 && flags & CLIP_TEXT != 0 && !view_only {
        if let Some(t) = clip_text(&p[4..]) {
            platform::clipboard_set(&t);
        }
        None
    } else {
        None
    }
}

fn rd<const N: usize>(r: &mut impl Read) -> io::Result<[u8; N]> {
    let mut b = [0u8; N];
    r.read_exact(&mut b)?;
    Ok(b)
}

/// A viewer on this local network (private, link-local or loopback address) or on this PC's
/// tailnet (Tailscale's 100.64/10 and fd7a:115c:a1e0::/48): the user's own devices. The share
/// port isn't something people forward from the internet, so these can't be strangers'.
fn near(ip: std::net::IpAddr) -> bool {
    use std::net::IpAddr;
    let ip = match ip {
        IpAddr::V6(v6) => match v6.to_ipv4_mapped() {
            Some(v4) => IpAddr::V4(v4),
            None => IpAddr::V6(v6),
        },
        v4 => v4,
    };
    match ip {
        IpAddr::V4(v4) => {
            let o = v4.octets();
            v4.is_private() || v4.is_loopback() || v4.is_link_local() || (o[0] == 100 && o[1] & 0xc0 == 64)
        }
        IpAddr::V6(v6) => {
            let s = v6.segments();
            v6.is_loopback() || s[0] & 0xffc0 == 0xfe80 || s[0] & 0xfe00 == 0xfc00 // link-local, ULA (Tailscale's too)
        }
    }
}

/// Serve one connection, then hand back the memory it freed. Only here is everything it held
/// gone, the shared capture's 4K frames included (about 33 MB each). Freed earlier, malloc kept
/// them cached: a 7-second viewer left 127 MB counted against Itda for hours. The capture
/// stream winds down on its own threads, so look again once it has settled.
fn serve(c: TcpStream, peer: SocketAddr, cfg: &Config, stop: &AtomicBool, place: Option<Place>) -> io::Result<()> {
    let r = crate::pool::run(|| serve_viewer(c, peer, cfg, stop, place));
    crate::pool::release_free_memory();
    std::thread::spawn(|| {
        std::thread::sleep(SETTLE);
        if VIEWERS.lock().unwrap().is_empty() {
            crate::pool::release_free_memory();
        }
    });
    r
}

/// How long a departed viewer's capture takes to wind down.
const SETTLE: Duration = Duration::from_secs(10);

/// Connections that haven't given the password: at most this many from one address, and in all.
const MAX_UNSIGNED_PEER: usize = 16;
const MAX_UNSIGNED: usize = 64;
/// They have this long for all of the login, however slowly they send it.
const LOGIN_TIME: Duration = Duration::from_secs(if cfg!(test) { 2 } else { 30 });

/// `rd`, but never past `deadline`: each read gets only what is left.
fn rd_by<const N: usize>(c: &mut TcpStream, deadline: Instant) -> io::Result<[u8; N]> {
    let mut b = [0u8; N];
    let mut got = 0;
    while got < N {
        let left = deadline.checked_duration_since(Instant::now()).filter(|d| !d.is_zero());
        c.set_read_timeout(Some(left.ok_or_else(|| io::Error::new(io::ErrorKind::TimedOut, "login too slow"))?))?;
        match c.read(&mut b[got..]) {
            Ok(0) => return Err(io::ErrorKind::UnexpectedEof.into()),
            Ok(n) => got += n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(b)
}

/// How long the person at this PC has to answer "allow this connection?".
pub(crate) const ASK_TIME: Duration = Duration::from_secs(60);

/// Whether the other side closed `c` (looked at without waiting or taking anything from it).
fn hung_up(c: &TcpStream) -> bool {
    if c.set_nonblocking(true).is_err() {
        return true;
    }
    let looked = c.peek(&mut [0u8]);
    let back = c.set_nonblocking(false);
    match looked {
        Ok(n) => n == 0 || back.is_err(),
        Err(e) => !matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted) || back.is_err(),
    }
}

/// Asks the person at this PC. The question goes away, as a no, when its time is up or the
/// viewer left: an answer would come too late, and one more would open with each retry.
fn ask_user(c: &TcpStream, peer: &SocketAddr) -> io::Result<bool> {
    let (c, until) = (c.try_clone()?, Instant::now() + ASK_TIME);
    Ok(platform::ask_user(peer, move || Instant::now() >= until || hung_up(&c)))
}

fn serve_viewer(mut c: TcpStream, peer: SocketAddr, cfg: &Config, stop: &AtomicBool, place: Option<Place>) -> io::Result<()> {
    c.set_nodelay(true)?;
    crate::keepalive::watch(&c, crate::keepalive::VIEWER);
    let deadline = Instant::now() + LOGIN_TIME;
    c.write_all(b"RFB 003.008\n")?;
    let v: [u8; 12] = rd_by(&mut c, deadline)?;
    let minor: u32 = std::str::from_utf8(&v[8..11]).ok().and_then(|s| s.parse().ok()).unwrap_or(3);
    if minor >= 7 {
        c.write_all(&[1, 2])?;
        if rd_by::<1>(&mut c, deadline)?[0] != 2 {
            return Err(io::Error::other("client didn't pick VNC auth"));
        }
    } else {
        c.write_all(&2u32.to_be_bytes())?;
    }
    let mut challenge = [0u8; 16];
    let _ = getrandom::getrandom(&mut challenge);
    c.write_all(&challenge)?;
    let resp: [u8; 16] = rd_by(&mut c, deadline)?;
    let deny = |c: &mut TcpStream, why: &str| write_security_failure(c, minor, 1, why);
    let expected = vnc_response(&challenge, &cfg.password);
    if expected.iter().zip(resp).fold(0u8, |a, (x, y)| a | (x ^ y)) != 0 {
        crate::log!("share {peer}: wrong password");
        std::thread::sleep(Duration::from_secs(1)); // slow down guessing
        return deny(&mut c, "Authentication failed");
    }
    // The password was right: the rest may wait for the person at this PC.
    drop(place);
    c.set_read_timeout(Some(Duration::from_secs(30)))?;
    let trusted = cfg.trust_near && near(peer.ip());
    if trusted && cfg.ask {
        crate::log!("share {peer}: nearby device, no prompt");
    }
    if cfg.ask && !trusted && !ask_user(&c, &peer)? {
        crate::log!("share {peer}: refused, or not answered in time");
        return deny(&mut c, "The person at this PC declined");
    }
    // A platform that can't show the screen yet (macOS: Screen Recording not granted) says so
    // instead of sending black: the viewer's Itda falls back to the usual way in.
    if let Err(why) = platform::ready() {
        crate::log!("share {peer}: not ready: {why}");
        let status = if crate::rfb::classify(&why) == "hp_screen_denied" {
            crate::rfb::SCREEN_RECORDING_DENIED
        } else {
            1
        };
        return write_security_failure(&mut c, minor, status, &why.to_string());
    }
    // Keep the capture alive before reporting authentication success. A failed Mac
    // capture must be a reason-bearing refusal, so the gateway can use Screen Sharing.
    #[cfg(target_os = "macos")]
    let Some(cap) = capture_before_auth(&mut c, minor, platform::capture)? else { return Ok(()) };
    c.write_all(&0u32.to_be_bytes())?;
    let _shared: [u8; 1] = rd(&mut c)?;
    c.set_read_timeout(None)?;

    #[cfg(not(target_os = "macos"))]
    let cap = platform::capture();
    let size = {
        let mut c = cap.lock().unwrap();
        c.fit();
        (c.w, c.h)
    };
    let name = platform::name();
    let mut init = Vec::new();
    init.extend_from_slice(&(size.0 as u16).to_be_bytes());
    init.extend_from_slice(&(size.1 as u16).to_be_bytes());
    init.extend_from_slice(&PIXEL_FORMAT);
    init.extend_from_slice(&(name.len() as u32).to_be_bytes());
    init.extend_from_slice(name.as_bytes());
    c.write_all(&init)?;
    crate::log!("share {peer}: viewer in ({}x{})", size.0, size.1);

    let id = {
        let mut b = [0u8; 8];
        let _ = getrandom::getrandom(&mut b);
        u64::from_le_bytes(b)
    };
    VIEWERS.lock().unwrap().push((id, Viewer { peer: peer.ip().to_string(), since: crate::store::now() }, c.try_clone()?));
    changed();

    let (tx, rx) = channel();
    // At most one Frame waits in the channel: the pump takes the newest frame anyway.
    let woken = Arc::new(AtomicBool::new(false));
    let (wake, woken2, sound_tx) = (tx.clone(), woken.clone(), tx.clone());
    let waker = FrameWaker(platform::on_frame(Box::new(move || {
        if !woken2.swap(true, Relaxed) {
            let _ = wake.send(Msg::Frame);
        }
    })));
    let reader = c.try_clone()?;
    let cfg2 = cfg.clone();
    let steer: Steer = Arc::default();
    let steer2 = steer.clone();
    std::thread::spawn(move || {
        // The waker keeps the channel open, so say when the viewer is gone (also on a panic).
        let gone = Gone(tx);
        let _pool = crate::pool::Pool::new();
        let mut input = platform::Input::new(cfg2.cmd_as_ctrl, cfg2.view_only);
        let _ = read_client(BufReader::new(reader), &gone.0, &mut input, cfg2.view_only, &steer2);
        input.release_all();
    });
    let sound = sound_waker(sound_tx);
    let r = Outbox::new(c.try_clone()?).and_then(|out| pump(&out, &rx, &woken, &cap, size, stop, cfg.view_only, &steer, sound));
    drop(waker);
    let _ = c.shutdown(Shutdown::Both);
    VIEWERS.lock().unwrap().retain(|(i, _, _)| *i != id);
    changed();
    crate::log!("share {peer}: viewer left");
    r
}

fn write_security_failure(out: &mut impl Write, minor: u32, status: u32, reason: &str) -> io::Result<()> {
    if minor < 8 {
        return out.write_all(&1u32.to_be_bytes());
    }
    out.write_all(&status.to_be_bytes())?;
    out.write_all(&(reason.len() as u32).to_be_bytes())?;
    out.write_all(reason.as_bytes())
}

/// Prepare an image before SecurityResult=success. Kept independent of native capture
/// so the failure handshake can be tested without permissions, a desktop or input events.
#[cfg(any(target_os = "macos", test))]
fn capture_before_auth<T>(out: &mut impl Write, minor: u32, create: impl FnOnce() -> Result<T, String>) -> io::Result<Option<T>> {
    match create() {
        Ok(c) => Ok(Some(c)),
        Err(why) => {
            write_security_failure(out, minor, 1, &why)?;
            Ok(None)
        }
    }
}

/// FramebufferUpdateRequest. Itda's Windows viewer asks for one pixel, non-incrementally, to
/// see that a silent link is alive. That is answered with those pixels alone: taken as the
/// whole screen, it blurred a still picture every few seconds (a video key frame, then the
/// lossless repaint of everything).
fn request(b: &[u8; 9]) -> Msg {
    let v = |i: usize| u16::from_be_bytes([b[i], b[i + 1]]) as usize;
    let (x, y, w, h) = (v(1), v(3), v(5), v(7));
    if b[0] == 0 && (1..=REFRESH_MAX).contains(&w) && (1..=REFRESH_MAX).contains(&h) {
        return Msg::Refresh { x, y, w, h };
    }
    Msg::Request { incremental: b[0] != 0 }
}
/// The largest side answered that way (one tile); more is a real refresh.
const REFRESH_MAX: usize = 64;

/// Client → server messages. Input is applied right here; the rest goes to the pump.
/// `view_only`: besides input, the viewer's clipboard isn't taken either.
fn read_client(mut r: BufReader<TcpStream>, tx: &Sender<Msg>, input: &mut platform::Input, view_only: bool, steer: &Steer) -> io::Result<()> {
    loop {
        let _pool = crate::pool::Pool::new(); // (input and the pasteboard autorelease)
        // A held Ctrl/Alt/Win must not outlive the person holding it: a phone that goes to
        // sleep mid-gesture keeps the socket open but silent, and the PC would keep zooming
        // every app on Ctrl+wheel. Release modifiers after a quiet spell or a long hold.
        if input.modifiers_held() && input.last_key.elapsed() > platform::MOD_HOLD_MAX {
            input.release_modifiers("held too long");
        }
        let wait = r.buffer().is_empty() && input.modifiers_held();
        r.get_ref().set_read_timeout(wait.then_some(platform::MOD_QUIET))?;
        let t = match rd::<1>(&mut r) {
            Ok(b) => b[0],
            Err(e) if matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut) => {
                input.release_modifiers("viewer went quiet");
                continue;
            }
            Err(e) => return Err(e),
        };
        if wait {
            r.get_ref().set_read_timeout(None)?;
        }
        match t {
            0 => {
                let b: [u8; 19] = rd(&mut r)?;
                let _ = tx.send(Msg::Format(PixelFormat::from_viewer(&b[3..])?));
            }
            2 => {
                let b: [u8; 3] = rd(&mut r)?;
                let n = u16::from_be_bytes([b[1], b[2]]) as usize;
                let mut e = vec![0u8; n * 4];
                r.read_exact(&mut e)?;
                let _ = tx.send(Msg::Encodings(e.chunks_exact(4).map(|c| i32::from_be_bytes([c[0], c[1], c[2], c[3]])).collect()));
            }
            3 => {
                let b: [u8; 9] = rd(&mut r)?;
                let _ = tx.send(request(&b));
            }
            4 => {
                let b: [u8; 7] = rd(&mut r)?;
                input.key(b[0] != 0, u32::from_be_bytes([b[3], b[4], b[5], b[6]]));
            }
            5 => {
                let b: [u8; 5] = rd(&mut r)?;
                let (x, y) = (u16::from_be_bytes([b[1], b[2]]), u16::from_be_bytes([b[3], b[4]]));
                if !view_only {
                    *steer.lock().unwrap() = Some((x, y, Instant::now()));
                }
                input.pointer(b[0], x, y);
            }
            6 => {
                let b: [u8; 7] = rd(&mut r)?;
                let n = i32::from_be_bytes([b[3], b[4], b[5], b[6]]);
                let mut d = vec![0u8; n.unsigned_abs().min(16 << 20) as usize];
                r.read_exact(&mut d)?;
                if n < 0 {
                    if let Some(reply) = on_clip(&d, view_only) {
                        let _ = tx.send(Msg::Send(reply));
                    }
                } else if n > 0 && !view_only {
                    let text = String::from_utf8(d).unwrap_or_else(|e| e.into_bytes().iter().map(|&b| b as char).collect());
                    platform::clipboard_set(&text);
                }
            }
            251 => {
                // SetDesktopSize: we can't resize the PC's screens; the pump says so.
                let b: [u8; 7] = rd(&mut r)?;
                let mut d = vec![0u8; b[5] as usize * 16];
                r.read_exact(&mut d)?;
                let _ = tx.send(Msg::Resize);
            }
            MSG_RELATIVE_POINTER => {
                // Itda's relative pointer: buttons, then how far it moved (signed).
                let b: [u8; 5] = rd(&mut r)?;
                if !view_only {
                    // The viewer is moving it: keep it out of the picture (`steering`).
                    let mut s = steer.lock().unwrap();
                    let (x, y) = s.map_or((u16::MAX, u16::MAX), |(x, y, _)| (x, y));
                    *s = Some((x, y, Instant::now()));
                }
                input.pointer_relative(b[0], i16::from_be_bytes([b[1], b[2]]), i16::from_be_bytes([b[3], b[4]]));
            }
            crate::audio::MSG_QEMU => {
                if let Some(op) = crate::audio::read(&mut r)? {
                    let _ = tx.send(Msg::Audio(op));
                }
            }
            t @ (demand::MSG_CONTINUOUS | demand::MSG_FENCE) => {
                let _ = tx.send(Msg::Ext(demand::read(t, &mut r)?));
            }
            other => return Err(io::Error::other(format!("unknown client message {other}"))),
        }
    }
}

const ENC_DESKTOP_SIZE: i32 = -223;

/// Shortest time between two updates (~30 fps), and with a video encoder (~60 fps).
const FRAME: Duration = Duration::from_millis(33);
/// (macOS: a new ScreenCaptureKit frame goes out as soon as it arrives, at least VIDEO_FRAME
/// apart, woken by the capture (Msg::Frame) or at the latest every VIDEO_POLL; Windows keeps
/// its 16 ms capture timer.)
const VIDEO_FRAME: Duration = Duration::from_millis(if cfg!(target_os = "macos") { 14 } else { 16 });
const VIDEO_POLL: Duration = Duration::from_millis(16);
/// How long the screen stands still before video is repainted losslessly. On macOS long enough
/// that a short pause in motion doesn't start a full repaint that delays the next frames.
const REFINE: Duration = Duration::from_millis(if cfg!(target_os = "macos") { 500 } else { 250 });
/// The most tiles a change may touch and still go out losslessly instead of as video: a
/// caret, a clock or a spinner, not a scrolled page (4K: 42 of 2040 tiles, 1080p: 10 of 510).
fn small_change(w: usize, h: usize) -> usize {
    (w.div_ceil(crate::enc::TILE) * h.div_ceil(crate::enc::TILE) / 48).max(8)
}
/// The most bytes such a lossless change may take (else video is cheaper and goes instead).
const SMALL_BYTES: usize = 64 * 1024;

/// The bitrate a viewer's video starts at, and the most its rate control (rate.rs) asks for:
/// about 2 bits a pixel a second, within 3–16 Mbit/s (a 4K screen: 16, 1080p: 4). It was
/// three times that, up to 40 Mbit/s: a 4K screen in motion took 5 MB/s on any link fast
/// enough to carry it. Screen content holds up well at this rate, and once the picture
/// stands still the lossless repaint sharpens it anyway.
pub(crate) fn video_bitrate(w: usize, h: usize) -> u32 {
    ((w * h * 2) as u32).clamp(3_000_000, 16_000_000)
}

/// Whether only the moving part of the screen goes out as video (region.rs), for viewers that
/// take scaled video. Off unless the file `region-video` next to the settings says "on"; read
/// when a viewer connects.
fn region_video() -> bool {
    !cfg!(test) && std::fs::read_to_string(crate::store::dir().join("region-video")).is_ok_and(|s| s.trim() == "on")
}

const _: () = assert!(crate::region::TILE == crate::enc::TILE);

/// Flags of the first video in a box: forget every decoder of this viewer (bit 1), this
/// rectangle's included (H264_RESET). A viewer keeps one per rectangle and boxes come and go.
const BOX_RESET: u32 = crate::enc::H264_RESET | 2;

/// Region video for one viewer: what goes where (`plan`), and the box's own H.264 stream.
struct Regional {
    plan: Region,
    video: Option<Video>,
    /// When to try again after the box couldn't be encoded.
    retry: VideoRetry,
    /// The box the viewer's decoder is following; None: the next one starts with a key frame.
    live: Option<Rect>,
    /// The box last given to the encoder, whether or not a picture came out.
    tried: Option<Rect>,
    /// Tells whether tiles are small losslessly (never with the connection's own encoder).
    sizer: crate::enc::Sizer,
    /// Boxes only on a link that shows room for them (`Rate::roomy`); tests can do without.
    careful: bool,
    repair: crate::region::Repair,
}

/// What `Regional::update` made of a frame.
enum Regionally {
    /// Nothing: send the whole screen as without region video.
    Whole,
    /// The update is complete; `video` if a box is part of it.
    Sent { video: bool },
    /// The encoder dropped the frame: nothing to send, try again.
    Dropped,
    /// The box can't be encoded.
    Failed,
}

impl Regional {
    fn new(careful: bool) -> Regional {
        Regional { careful, plan: Region::new(REFINE), video: None, retry: Default::default(), live: None, tried: None, sizer: Default::default(), repair: Default::default() }
    }

    /// The box couldn't be encoded: whole-screen video for now.
    fn failed(&mut self, now: Instant) {
        (self.video, self.live, self.tried) = (None, None, None);
        self.retry.failed(now);
    }

    /// Put into `u` what brings the viewer from `prev` to `frame` (both w×h). A box is at most
    /// `max_area` pixels, its video at most `bps`; `roomy` as `Region::plan` takes it.
    #[allow(clippy::too_many_arguments)]
    fn update(&mut self, u: &mut Update, enc: &mut Encoder, frame: &[u32], prev: &[u32], w: usize, h: usize, max_area: usize, roomy: bool, bps: u32, pf: &PixelFormat, drops: &mut Drops, make: MakeVideo) -> io::Result<Regionally> {
        let Regional { plan, video, retry: _, live, tried, sizer, careful, repair } = self;
        let now = Instant::now();
        plan.screen(w, h, small_change(w, h));
        let changed = plan.changed(frame, prev);
        let tiles: Vec<Rect> = (0..w.div_ceil(crate::enc::TILE) * h.div_ceil(crate::enc::TILE)).map(|t| plan.tile(t)).collect();
        let cheap = |of: &[usize]| {
            let of: Vec<_> = of.iter().map(|&t| tiles[t]).map(|r| (r.x, r.y, r.w, r.h)).collect();
            sizer.fits(frame, w, &of, pf, true, SMALL_BYTES).unwrap_or(false)
        };
        let video_box = match plan.plan(&changed, max_area, roomy || !*careful, cheap, now) {
            Plan::Whole => return Ok(Regionally::Whole),
            Plan::Exact => None,
            Plan::Box(b) => Some(b),
        };
        // The box first: nothing may have gone through `enc` when its frame is dropped.
        let mut sent = None;
        if let Some(b) = video_box {
            // Another size; or another place, with nothing out yet for the last one: an encoder
            // that holds pictures back would give that place's here.
            if video.as_ref().map(|v| v.source()) != Some((b.w, b.h)) || (live.is_none() && *tried != Some(b)) {
                (*video, *live) = (make(b.w, b.h, b.w, b.h), None);
                if let Some(v) = video.as_mut().filter(|v| bps < v.bitrate()) {
                    v.set_bitrate(bps);
                }
            }
            let Some(v) = video.as_mut() else { return Ok(Regionally::Failed) };
            *tried = Some(b);
            let fresh = *live != Some(b);
            if fresh {
                *live = None;
            }
            let encode = Instant::now();
            let data = match v.encode(&frame[b.y * w + b.x..], w, fresh) {
                Ok(data) => data,
                Err(e) => {
                    crate::log!("region video encoder failed: {e}");
                    return Ok(Regionally::Failed);
                }
            };
            crate::trace::since("encode", encode);
            if !data.is_empty() {
                drops.clear();
                u.h264(b.x as u16, b.y as u16, b.w as u16, b.h as u16, if fresh { BOX_RESET } else { 0 }, &data);
                plan.sent_video(&b);
                *live = Some(b);
                sent = Some(b);
            } else if cfg!(target_os = "macos") && u.rects == 0 && drops.skip(now) {
                return Ok(Regionally::Dropped);
            }
        }
        // Losslessly: what changed and isn't in the video, and lossy tiles that now stand still
        // (all of them once there is no motion; next to some, only what `Repair` allows).
        let (still, at_once) = plan.repairs(video_box, now);
        let mut send = vec![false; tiles.len()];
        changed.iter().filter(|&&t| !sent.is_some_and(|b| plan.covers(&b, t))).for_each(|&t| send[t] = true);
        if at_once {
            still.iter().for_each(|&t| send[t] = true);
        }
        let cols = w.div_ceil(crate::enc::TILE);
        enc.changes(u, frame, prev, w, h, true, |x, y, _, _| send[y / crate::enc::TILE * cols + x / crate::enc::TILE], pf, true)?;
        (0..send.len()).filter(|&t| send[t]).for_each(|t| plan.sent_exact(t));
        if !at_once {
            // (A box's encoder may use far less than the whole screen's bitrate: the rest of that
            // isn't for repairs, or together they'd fill a link that carries the video easily.)
            let bps = video.as_ref().map_or(bps, |v| bps.min(v.bitrate()));
            repair.update(bps as usize / 8 / 60, u.buf.len());
            for t in still {
                if !repair.ready() {
                    break;
                }
                let (r, before) = (tiles[t], u.buf.len());
                enc.rect(&mut u.buf, frame, w, r.x, r.y, r.w, r.h, pf, true)?;
                u.rects += 1;
                plan.sent_exact(t);
                repair.sent(u.buf.len() - before);
            }
        }
        Ok(Regionally::Sent { video: sent.is_some() })
    }
}

/// A platform's hardware video encoder for one viewer (one H.264 stream).
pub(crate) trait VideoEncode: Send {
    /// The encoded picture size (the screen's rounded down to even, or smaller when scaling).
    fn size(&self) -> (usize, usize);
    /// The size of the frames it takes (the screen's).
    fn source(&self) -> (usize, usize);
    /// Encode a frame (rows of `stride` pixels); `key` asks for an IDR with parameter sets.
    fn encode(&mut self, px: &[u32], stride: usize, key: bool) -> io::Result<Vec<u8>>;
    /// The bitrate it was made with: the most the rate control (rate.rs) asks for.
    fn bitrate(&self) -> u32;
    /// Aim for `bps` from the next frame on.
    fn set_bitrate(&mut self, bps: u32);
    /// Whether a picture may be larger than its even part of the bitrate when they are few
    /// (`Rate::spare`). For an encoder that gives each a fixed part however few there are.
    fn set_spare(&mut self, _spare: bool) {}
    /// macOS can encode the immutable SCK buffer itself, avoiding an encoder staging copy.
    /// Other implementations can keep using the CPU-pixel path.
    #[cfg(target_os = "macos")]
    fn encode_buffer(&mut self, _buffer: &objc2_core_video::CVPixelBuffer, _key: bool) -> Option<io::Result<Vec<u8>>> {
        None
    }
}
pub(crate) type Video = Box<dyn VideoEncode>;
/// Makes one, for a screen's (or box's) size and the picture's (`platform::video`).
type MakeVideo = fn(usize, usize, usize, usize) -> Option<Video>;

/// Server → client: capture, diff, encode, send.
/// Frames the encoder gave nothing for. Skipping them is right for a rate-control drop, which
/// the next attempt makes up for; but nothing may stay unsent for long (an encoder that keeps
/// answering empty, the last picture before the screen stops): past MAX_SKIP the picture goes
/// out losslessly instead, as before.
#[derive(Default)]
struct Drops {
    since: Option<Instant>,
}

const MAX_SKIP: Duration = Duration::from_millis(100);

impl Drops {
    /// The encoder gave nothing at `now`: skip this frame?
    fn skip(&mut self, now: Instant) -> bool {
        let since = *self.since.get_or_insert(now);
        if now.duration_since(since) < MAX_SKIP {
            return true;
        }
        self.since = None; // sent losslessly: the next drop may be skipped again
        false
    }

    /// The encoder gave a picture.
    fn clear(&mut self) {
        self.since = None;
    }
}

/// When to try the video encoder again after it failed. It can fail for a moment (the PC woke
/// up, the graphics driver restarted), and without it anything that moves goes out losslessly,
/// slowly. A platform without one is asked less and less often.
#[derive(Default)]
struct VideoRetry {
    at: Option<Instant>,
    wait: Duration,
}

const VIDEO_RETRY: Duration = Duration::from_secs(2);
const VIDEO_RETRY_MOST: Duration = Duration::from_secs(300);

impl VideoRetry {
    fn failed(&mut self, now: Instant) {
        // (Long fine since the last try: a new failure, not the same one going on.)
        let fine = self.at.is_none_or(|at| now.saturating_duration_since(at) > VIDEO_RETRY_MOST);
        self.wait = if fine { VIDEO_RETRY } else { (self.wait * 2).min(VIDEO_RETRY_MOST) };
        self.at = Some(now + self.wait);
    }

    /// Whether video may be used, or tried.
    fn ready(&self, now: Instant) -> bool {
        self.at.is_none_or(|at| now >= at)
    }
}

/// How long a macOS video pump waits for its next capture: the rest of the frame gap once a
/// new frame has arrived, else until the fallback poll.
fn video_wait(gap: Duration, since_capture: Duration, arrived: bool) -> Duration {
    gap.saturating_sub(since_capture).max(if arrived { Duration::ZERO } else { VIDEO_POLL })
}

/// Stops a viewer's frame wakes when its connection ends.
struct FrameWaker(u64);
impl Drop for FrameWaker {
    fn drop(&mut self) {
        platform::off_frame(self.0);
    }
}

/// Tells the pump its viewer's connection was closed once the reader thread ends.
struct Gone(Sender<Msg>);
impl Drop for Gone {
    fn drop(&mut self) {
        let _ = self.0.send(Msg::Gone);
    }
}

/// Wakes a pump for captured sound; one Msg::Sound at a time waits in the channel (the pump
/// takes all waiting audio at once).
struct SoundWaker {
    flag: Arc<AtomicBool>,
    wake: Arc<dyn Fn() + Send + Sync>,
}

fn sound_waker(tx: Sender<Msg>) -> SoundWaker {
    let flag = Arc::new(AtomicBool::new(false));
    let f = flag.clone();
    SoundWaker {
        flag,
        wake: Arc::new(move || {
            if !f.swap(true, Relaxed) {
                let _ = tx.send(Msg::Sound);
            }
        }),
    }
}

#[allow(clippy::too_many_arguments)]
fn pump(out: &Outbox, rx: &Receiver<Msg>, woken: &AtomicBool, cap: &Mutex<platform::Capture>, size: (usize, usize), stop: &AtomicBool, view_only: bool, steer: &Steer, sound: SoundWaker) -> io::Result<()> {
    pump_with(out, rx, woken, cap, size, stop, view_only, steer, sound, region_video().then(|| Regional::new(true)), platform::video)
}

/// `pump`, with region video or without (then exactly as before there was any).
#[allow(clippy::too_many_arguments)]
fn pump_with(out: &Outbox, rx: &Receiver<Msg>, woken: &AtomicBool, cap: &Mutex<platform::Capture>, mut size: (usize, usize), stop: &AtomicBool, view_only: bool, steer: &Steer, sound: SoundWaker, mut regional: Option<Regional>, make: MakeVideo) -> io::Result<()> {
    let mut pf = PixelFormat::parse(&PIXEL_FORMAT);
    let mut encs: Vec<i32> = Vec::new();
    let mut demand = Demand::default();
    // The displays the viewer was last told about (ExtendedDesktopSize), re-read every
    // second; and an unanswered SetDesktopSize.
    let mut told: Option<Vec<Screen>> = None;
    let mut screens: Vec<Screen> = Vec::new();
    let mut screens_read = Instant::now() - Duration::from_secs(10);
    let mut refuse_resize = false;
    let mut last_capture = Instant::now() - FRAME;
    // A capture frame arrived since the last capture (macOS): send it once the gap allows.
    let mut arrived = false;
    // The encoder dropped the last frame (macOS: its rate control under heavy motion): encode
    // the picture again at the next frame time, even if the capture has nothing newer.
    let mut redo = false;
    let mut drops = Drops::default();
    let mut prev: Vec<u32> = Vec::new();
    let mut enc = Encoder::new();
    let mut sizer = crate::enc::Sizer::default();
    // H.264 for this viewer: the encoder (made when first needed), when to try again after it
    // failed, whether the next video rectangle must reset the viewer's decoder, the last frame
    // painted losslessly, and when the screen last changed.
    let mut video: Option<Video> = None;
    let mut video_retry = VideoRetry::default();
    // Its bitrate, adapted to what the link carries (rate.rs).
    let mut rate: Option<crate::rate::Rate> = None;
    // Its picture size, for viewers that scale it up (vscale.rs).
    let mut scaler = crate::vscale::Scaler::new(Instant::now());
    // The encoder's bitrate never above this: a picture the viewer's window made small needs
    // only its own size's (a 4K screen in a small window: 720p's 3 Mbit/s, not 4K's 16).
    let mut bitrate_cap = u32::MAX;
    // The most the encoder that made the last picture takes: that, or a box's own (`Regional`).
    let mut in_use = u32::MAX;
    let mut reset = true;
    let mut exact: Vec<u32> = Vec::new();
    let mut last_change = Instant::now();
    // The shared capture's frame this viewer last grabbed (see Capture::fresh_since).
    let mut seen = u64::MAX;
    let mut u = Update::default();
    let mut clip_seq = platform::clipboard_seq();
    let mut clip_check = Instant::now();
    let mut ext_clip = false;
    // The cursor shape this viewer was last sent (when it draws the pointer itself).
    let mut sent_shape: Option<usize> = None;
    // Pointer Motion Change: what the viewer was last told (None: nothing yet), and since when
    // the pointer has been hidden here.
    let mut motion_told: Option<bool> = None;
    let mut win_key_told = false;
    let mut hidden_since: Option<Instant> = None;
    let mut audio = crate::audio::Stream::new(&crate::audio::HUB, platform::audio_supported(), sound.wake.clone());
    // The pointer's current shape (id and pixels), for sending and for drawing it in.
    let mut shape: Option<(usize, crate::enc::Cursor)> = None;
    // Where the pointer was drawn into the last grabbed picture (None: not drawn).
    let mut last_drawn: Option<(i32, i32, usize)> = None;
    // A picture with the pointer drawn in (macOS: the shared snapshot stays untouched).
    #[cfg(target_os = "macos")]
    let mut with_cursor: Vec<u32> = Vec::new();
    #[cfg(target_os = "macos")]
    let mut lock_watch = platform::LockWatch::new();
    loop {
        // One pool a turn: AppKit calls here (the cursor, the pasteboard) autorelease.
        let _pool = crate::pool::Pool::new();
        if stop.load(Relaxed) {
            return Ok(());
        }
        if out.dead() {
            return Err(io::Error::new(io::ErrorKind::BrokenPipe, "viewer connection lost"));
        }
        // Terminal shared-capture failure must close even an idle/view-only viewer.
        #[cfg(target_os = "macos")]
        cap.lock().unwrap().check()?;
        // A screen locked since the session began is only its picture here: end the session so
        // the viewer's Itda reconnects through Screen Sharing (see `LockWatch`).
        #[cfg(target_os = "macos")]
        lock_watch.check(Instant::now())?;
        // Wake for the viewer's messages, the next capture when an update is due, or a
        // clipboard check. Captures stay FRAME apart also when the screen doesn't change.
        let gap = if encs.contains(&ENC_ITDA_BACKGROUND) { BACKGROUND_FRAME } else if video.is_some() { VIDEO_FRAME } else { FRAME };
        let wait = match demand.due() {
            Some(_) if out.room() && video.is_some() && cfg!(target_os = "macos") => video_wait(gap, last_capture.elapsed(), arrived || redo),
            Some(_) if out.room() => gap.saturating_sub(last_capture.elapsed()),
            _ => gap,
        };
        let mut next = match rx.recv_timeout(wait.max(Duration::from_millis(1))) {
            Ok(m) => Some(m),
            Err(RecvTimeoutError::Timeout) => None,
            Err(RecvTimeoutError::Disconnected) => return Ok(()),
        };
        let mut reply = Vec::new();
        while let Some(m) = next {
            match m {
                Msg::Format(p) => {
                    pf = p;
                    prev.clear();
                }
                // Only Itda's view hints changed (a window resized, hidden or shown): no new
                // start (key frame, cursor, displays) for that.
                Msg::Encodings(e) if e.iter().filter(|&&x| !is_view_hint(x)).eq(encs.iter().filter(|&&x| !is_view_hint(x))) => {
                    demand.encodings(&e, &mut reply);
                    scaler.set_view(view_scale_of(&e));
                    encs = e;
                }
                Msg::Encodings(e) => {
                    demand.encodings(&e, &mut reply);
                    scaler.set_view(view_scale_of(&e));
                    if !e.contains(&ENC_H264) && video.take().is_some() {
                        rate = None;
                        // Back to ZRLE while the viewer shows a lossy picture: repaint it all.
                        prev.clear();
                        exact.clear();
                    }
                    if let Some(r) = regional.as_mut() {
                        r.live = None;
                        if !e.contains(&ENC_H264) {
                            r.video = None;
                        }
                    }
                    audio.encodings(&e);
                    if e.contains(&ENC_EXT_CLIPBOARD) && !ext_clip {
                        // Our capabilities: text, and the actions noVNC needs to send UTF-8.
                        ext_clip = true;
                        reply.extend(clip_msg(CLIP_CAPS | CLIP_TEXT | CLIP_REQUEST | CLIP_PEEK | CLIP_NOTIFY | CLIP_PROVIDE, &CLIP_MAX.to_be_bytes()));
                    }
                    reset = true;
                    sent_shape = None;
                    motion_told = None;
                    encs = e;
                    told = None; // (re)introduce the displays
                }
                Msg::Resize => refuse_resize = true,
                Msg::Frame => {
                    woken.store(false, Relaxed);
                    arrived = true;
                }
                Msg::Gone => return Ok(()),
                Msg::Send(m) => reply.extend(m),
                Msg::Audio(op) => audio.op(op, &mut reply),
                Msg::Sound => sound.flag.store(false, Relaxed),
                Msg::Request { incremental } => demand.request(incremental),
                // From the picture this viewer was last sent; before there is one, all of it.
                Msg::Refresh { x, y, w, h } => {
                    if prev.len() == size.0 * size.1 && x + w <= size.0 && y + h <= size.1 {
                        reply.extend_from_slice(&[0, 0, 0, 1]);
                        enc.rect(&mut reply, &prev, size.0, x, y, w, h, &pf, encs.contains(&ENC_ZRLE))?;
                    } else {
                        demand.request(false);
                    }
                }
                Msg::Ext(m) => {
                    if demand.ext(m, size.0, size.1, &mut reply) {
                        prev.clear();
                    }
                }
            }
            next = rx.try_recv().ok();
        }
        // Sound first, and only while the viewer keeps up (else it waits, its oldest dropped).
        audio.pump(out.room(), Instant::now(), &mut reply);
        out.send(reply)?;
        // Bitrate: learn from the acks, back off while the send queue is full, decide.
        let acks = demand.take_acks();
        if let (Some(r), Some(v)) = (rate.as_mut(), video.as_mut()) {
            acks.into_iter().for_each(|d| r.ack(d));
            if !out.room() && last_change.elapsed() < REFINE {
                r.held();
            }
            // (A change is waiting: on a still screen a full window means nothing.)
            if demand.full() && last_change.elapsed() < REFINE && cap.lock().unwrap().fresh_since(seen) {
                r.full();
            }
            r.limit(in_use);
            if let Some(bps) = r.tick(Instant::now()) {
                v.set_bitrate(bps.min(bitrate_cap));
                if let Some(b) = regional.as_mut().and_then(|r| r.video.as_mut()) {
                    b.set_bitrate(bps.min(b.bitrate()));
                }
                crate::trace::add("kbps", bps as f32 / 1000.0);
            }
            v.set_spare(r.spare());
        }
        // Local clipboard changed → offer it to the viewer (not one that may only watch).
        if !view_only && clip_check.elapsed() > Duration::from_millis(500) {
            clip_check = Instant::now();
            if let Some(t) = clip_changed(&mut clip_seq, platform::clipboard_seq(), platform::clipboard_get) {
                if ext_clip {
                    out.send(clip_provide(&t))?;
                } else {
                    let b = t.replace("\r\n", "\n").into_bytes();
                    let mut m = vec![3, 0, 0, 0];
                    m.extend_from_slice(&(b.len() as u32).to_be_bytes());
                    m.extend_from_slice(&b);
                    out.send(m)?;
                }
            }
        }
        if demand.stalled() {
            return Err(io::Error::new(io::ErrorKind::TimedOut, "viewer stopped acknowledging updates"));
        }
        let Some(incremental) = demand.due() else { continue };
        if last_capture.elapsed() < gap || !out.room() {
            continue; // (a viewer that's behind gets the changes together later)
        }
        // A viewer that draws the pointer itself gets its shape, and the picture without it
        // while the pointer is where the viewer put it; anyone else (a view-only viewer, one
        // that can't draw it, or when someone else moves it) gets it drawn in.
        let can_draw = !view_only && (encs.contains(&ENC_CURSOR) || encs.contains(&ENC_VMWARE_CURSOR));
        let pointer = cap.lock().unwrap().pointer();
        let draw_cursor = !can_draw || pointer.is_none_or(|p| !steering(*steer.lock().unwrap(), p.x, p.y, Instant::now()));
        let drawn = pointer.filter(|_| draw_cursor).map(|p| (p.x, p.y, p.shape));
        if let Some(p) = pointer.filter(|p| shape.as_ref().is_none_or(|s| s.0 != p.shape)) {
            if let Some(c) = platform::cursor_shape(p.shape) {
                shape = Some((p.shape, c));
            }
        }
        // Hidden for a moment (Windows hides it while typing) isn't a game: only after HIDDEN_FOR.
        let now = Instant::now();
        hidden_since = if pointer.is_some_and(|p| p.shape == 0) { hidden_since.or(Some(now)) } else { None };
        let hidden = hidden_since.is_some_and(|t| now.duration_since(t) >= HIDDEN_FOR);
        let motion_due = !view_only && encs.contains(&ENC_POINTER_MOTION) && motion_told != Some(hidden);
        let win_key_due = cfg!(windows) && !view_only && !win_key_told && encs.contains(&ENC_ITDA_WIN_KEY);
        // With video and nothing new captured, there is nothing to encode until the still
        // repaint is due: skip the copy and compare of a whole frame.
        // (A viewer whose history was just reset, with `prev` cleared, always grabs.)
        if video.is_some() && incremental && !prev.is_empty() && last_change.elapsed() < REFINE && !redo && drawn == last_drawn && !motion_due && !win_key_due && !cap.lock().unwrap().fresh_since(seen) {
            // (A Frame can name a frame this pump already took: back to the fallback poll.)
            arrived = false;
            continue;
        }
        last_capture = Instant::now();
        arrived = false;
        redo = false;
        // The size this viewer was last given (another viewer's capture may have resized it).
        let (w0, h0) = size;
        #[cfg(target_os = "macos")]
        let snapshot = cap.lock().unwrap().snapshot();
        #[cfg(target_os = "macos")]
        let (ox, oy, w, h) = (snapshot.x, snapshot.y, snapshot.w, snapshot.h);
        #[cfg(target_os = "macos")]
        { seen = snapshot.generation; }
        // ScreenCaptureKit leaves the pointer out: draw it into a copy where needed, which is
        // then encoded from memory rather than from the capture's own buffer.
        #[cfg(target_os = "macos")]
        let (frame, native) = match (drawn, shape.as_ref().filter(|s| Some(s.0) == drawn.map(|d| d.2))) {
            (Some((x, y, _)), Some((_, c))) => {
                with_cursor.clear();
                with_cursor.extend_from_slice(&snapshot.pixels);
                c.draw(&mut with_cursor, w, h, x - c.hx as i32, y - c.hy as i32);
                (with_cursor.as_slice(), None)
            }
            _ => (snapshot.pixels.as_slice(), snapshot.native.clone()),
        };
        // Windows keeps its Desktop Duplication frame borrowed until this update is done.
        // On macOS the capture lock is already released: slow encoders and lossless
        // repaints cannot stop another viewer from taking its own immutable snapshot.
        #[cfg(not(target_os = "macos"))]
        let mut cap = cap.lock().unwrap();
        #[cfg(not(target_os = "macos"))]
        cap.fit(); // (grab does too) the virtual desktop's corner, read before the frame borrows cap
        #[cfg(not(target_os = "macos"))]
        let (ox, oy) = (cap.x, cap.y);
        // The frame this grab gives (one that turns up meanwhile only costs an extra pass).
        #[cfg(not(target_os = "macos"))]
        let g = cap.generation();
        #[cfg(not(target_os = "macos"))]
        { seen = g.wrapping_add(u64::from(cap.fresh_since(g))); }
        #[cfg(not(target_os = "macos"))]
        let (w, h, frame) = cap.grab(draw_cursor);
        last_drawn = drawn;
        size = (w, h);
        u.start();
        if audio.confirm(&mut u.buf) {
            u.rects += 1;
        }
        let mut new_shape = None;
        if let Some((id, c)) = shape.as_ref().filter(|s| can_draw && sent_shape != Some(s.0)) {
            if c.encode(&mut u.buf, &pf, &encs) {
                u.rects += 1;
            }
            new_shape = Some(*id);
        }
        if motion_due {
            pointer_motion(&mut u.buf, hidden);
            u.rects += 1;
        }
        if win_key_due {
            u.buf.extend_from_slice(&[0; 8]);
            u.buf.extend_from_slice(&ENC_ITDA_WIN_KEY.to_be_bytes());
            u.rects += 1;
        }
        let ext = encs.contains(&ENC_EXT_DESKTOP_SIZE);
        if ext && ((w, h) != (w0, h0) || screens_read.elapsed() >= Duration::from_secs(1)) {
            screens_read = Instant::now();
            screens = screens_in(ox, oy, w, h, &platform::monitors());
        }
        if ext && (told.as_ref() != Some(&screens) || (w, h) != (w0, h0) || refuse_resize) {
            // Each display of this PC, so the viewer can show one of them (or one window each).
            // Reason 1 / status 1 answers a SetDesktopSize: resizing isn't allowed here.
            let answer = u16::from(refuse_resize);
            ext_desktop_size(&mut u.buf, answer, answer, w as u16, h as u16, &screens);
            u.rects += 1;
            told = Some(screens.clone());
            refuse_resize = false;
            if (w, h) != (w0, h0) {
                prev.clear();
            }
        } else if (w, h) != (w0, h0) && encs.contains(&ENC_DESKTOP_SIZE) {
            u.buf.extend_from_slice(&[0, 0, 0, 0]);
            u.buf.extend_from_slice(&(w as u16).to_be_bytes());
            u.buf.extend_from_slice(&(h as u16).to_be_bytes());
            u.buf.extend_from_slice(&ENC_DESKTOP_SIZE.to_be_bytes());
            u.rects += 1;
            prev.clear();
        }
        let full = !incremental || prev.len() != frame.len();
        let zrle = encs.contains(&ENC_ZRLE);
        // The picture size: the screen's, or for a viewer that scales video what the bitrate
        // can fill. (The rate control's ceiling is the screen's: it stays the same for any size.)
        let ceiling = video_bitrate(w, h);
        let coded = if encs.contains(&ENC_ITDA_SCALED_VIDEO) {
            scaler.size(w, h, rate.as_ref().map_or(ceiling, |r| r.bitrate()), ceiling, Instant::now())
        } else {
            (w & !1, h & !1)
        };
        // (The picture's size, not the screen's: a 5120-wide one is sent smaller.)
        let want_video = video_retry.ready(Instant::now()) && encs.contains(&ENC_H264) && coded.0.max(coded.1) <= crate::vscale::MOST;
        let was_cap = std::mem::replace(&mut bitrate_cap, if encs.contains(&ENC_ITDA_SCALED_VIDEO) && scaler.view_limited() { video_bitrate(coded.0, coded.1) } else { u32::MAX });
        if bitrate_cap != was_cap {
            if let (Some(r), Some(v)) = (rate.as_ref(), video.as_mut().filter(|v| v.size() == coded)) {
                v.set_bitrate(r.bitrate().min(bitrate_cap));
            }
        }
        if want_video && video.as_ref().map(|v| (v.source(), v.size())) != Some(((w, h), coded)) {
            let was = video.as_ref().filter(|v| v.source() == (w, h)).map_or((w & !1, h & !1), |v| v.size());
            video = make(w, h, coded.0, coded.1);
            if video.is_none() {
                video_retry.failed(Instant::now());
            }
            if let Some(v) = video.as_mut() {
                // A new size: keep what the link has shown it can carry.
                let r = rate.get_or_insert_with(|| crate::rate::Rate::new(v.bitrate(), Instant::now()));
                r.rebase(v.bitrate());
                v.set_spare(r.spare());
                if r.bitrate().min(bitrate_cap) < v.bitrate() {
                    v.set_bitrate(r.bitrate().min(bitrate_cap));
                }
                if v.size() != was {
                    crate::log!("video: {}x{} -> {}x{} at {:.1} Mbit/s", was.0, was.1, v.size().0, v.size().1, r.bitrate().min(bitrate_cap) as f64 / 1e6);
                }
            }
            reset = true;
        }
        let mut lossless = true;
        // Region video (region.rs), when on: only a box around the motion as video. `regionally`:
        // this update is done; `whole`: the motion is too large for that, so on as without it.
        let (mut regionally, mut whole) = (false, false);
        if let Some(r) = regional.as_mut().filter(|r| r.retry.ready(Instant::now()) && video.is_some() && want_video && zrle && !full && encs.contains(&ENC_ITDA_SCALED_VIDEO) && demand.whole(w, h)) {
            // At the screen's own pixels a box as large as the scaled picture costs the same.
            let max_area = (coded.0 * coded.1).min(w * h / 2);
            match r.update(&mut u, &mut enc, frame, &prev, w, h, max_area, rate.as_ref().is_none_or(|r| r.roomy()), rate.as_ref().map_or(ceiling, |r| r.bitrate()), &pf, &mut drops, make)? {
                Regionally::Whole => whole = true,
                Regionally::Sent { video } => {
                    regionally = true;
                    lossless = r.plan.exact();
                    if !lossless {
                        exact.clear();
                    }
                    if video {
                        last_change = Instant::now();
                        in_use = r.video.as_ref().map_or(u32::MAX, |v| v.bitrate());
                        // The viewer dropped the whole screen's decoder for the box's.
                        reset = true;
                    }
                }
                Regionally::Dropped => {
                    crate::trace::add("dropped", 1.0);
                    redo = true;
                    continue;
                }
                Regionally::Failed => {
                    r.failed(Instant::now());
                    exact.clear();
                    reset = true;
                }
            }
        }
        // A few tiles changed (a blinking caret, a clock, a spinner): send them losslessly
        // rather than the whole screen as (scaled, 4:2:0) video, and don't count them as motion,
        // or a screen with one would never get its still repaint and would stay blurred. Past
        // REFINE since the last video, this is that repaint.
        let mut small = false;
        let few = if !regionally && !whole && video.is_some() && want_video && !full && prev[..] != frame[..] { crate::enc::few_changed_tiles(frame, &prev, w, h, small_change(w, h)) } else { None };
        if let Some(mut tiles) = few {
            if last_change.elapsed() >= REFINE {
                enc.changes(&mut u, frame, &exact, w, h, exact.len() != frame.len(), |x, y, tw, th| demand.covers(x, y, tw, th), &pf, zrle)?;
                small = true;
            } else {
                tiles.retain(|&(x, y, tw, th)| demand.covers(x, y, tw, th));
                // Detailed enough to cost more than video: video after all. (Known before
                // encoding: `enc`'s output must never be dropped, see Sizer.)
                small = sizer.fits(frame, w, &tiles, &pf, zrle, SMALL_BYTES)?;
                if small {
                    enc.changes(&mut u, frame, &prev, w, h, false, |x, y, tw, th| demand.covers(x, y, tw, th), &pf, zrle)?;
                    // Exact now only if the rest of the picture was (no lossy video since).
                    lossless = exact.len() == prev.len() && exact[..] == prev[..];
                }
            }
        }
        match video.as_mut().filter(|_| want_video) {
            _ if small || regionally => {}
            Some(v) if full || prev[..] != frame[..] => {
                let (vw, vh) = (w & !1, h & !1);
                let key = reset || !incremental;
                let encode = Instant::now();
                #[cfg(target_os = "macos")]
                let encoded = native.as_deref().and_then(|buffer| v.encode_buffer(buffer, key))
                    .unwrap_or_else(|| v.encode(frame, w, key));
                #[cfg(not(target_os = "macos"))]
                let encoded = v.encode(frame, w, key);
                crate::trace::since("encode", encode);
                match encoded {
                    // Dropped by the encoder's rate control (macOS, heavy motion such as video):
                    // send nothing now and encode the picture again next frame. A lossless
                    // repaint of fast-changing pixels would be large and hold up what follows.
                    Ok(data) if data.is_empty() && cfg!(target_os = "macos") && incremental && !full && u.rects == 0 && drops.skip(Instant::now()) => {
                        crate::trace::add("dropped", 1.0);
                        redo = true;
                        continue;
                    }
                    // Nothing out for this frame (an encoder still buffering): send it losslessly
                    // and keep any pending reset for the first real picture.
                    Ok(data) if data.is_empty() => {
                        enc.changes(&mut u, frame, &prev, w, h, full, |x, y, tw, th| demand.covers(x, y, tw, th), &pf, zrle)?;
                        // Only the changed tiles are exact now: unless the picture was exact before
                        // (no lossy video since), the still repaint must still cover everything.
                        lossless = full || (exact.len() == prev.len() && exact[..] == prev[..]);
                    }
                    Ok(data) => {
                        drops.clear();
                        // The rectangle is the whole (even) screen; a scaled picture fills it.
                        u.h264(0, 0, vw as u16, vh as u16, if reset { crate::enc::H264_RESET } else { 0 }, &data);
                        reset = false;
                        lossless = false;
                        last_change = Instant::now();
                        in_use = bitrate_cap;
                        // The whole picture is now lossy: the still repaint must cover it all.
                        exact.clear();
                    }
                    Err(e) => {
                        crate::log!("video encoder failed, back to ZRLE: {e}");
                        video = None;
                        video_retry.failed(Instant::now());
                        enc.changes(&mut u, frame, &prev, w, h, true, |x, y, tw, th| demand.covers(x, y, tw, th), &pf, zrle)?;
                    }
                }
            }
            // Still: repaint what changed since the last exact picture, losslessly.
            Some(_) => {
                if last_change.elapsed() >= REFINE && exact[..] != frame[..] {
                    enc.changes(&mut u, frame, &exact, w, h, exact.len() != frame.len(), |x, y, tw, th| demand.covers(x, y, tw, th), &pf, zrle)?;
                } else if exact[..] != frame[..] {
                    // Not repainted yet (an update with only a new cursor shape): the viewer's
                    // picture is still the lossy one.
                    lossless = false;
                }
            }
            None => enc.changes(&mut u, frame, &prev, w, h, full, |x, y, tw, th| demand.covers(x, y, tw, th), &pf, zrle)?,
        }
        if !u.finish() {
            continue; // nothing changed: keep the request pending
        }
        if lossless {
            exact.clear();
            exact.extend_from_slice(frame);
        }
        if let Some(r) = regional.as_mut().filter(|_| !regionally) {
            r.plan.sent_all(lossless);
            if !reset {
                r.live = None; // whole-screen video took over the viewer's decoder
            }
        }
        demand.sent(u.buf.len(), &mut u.buf);
        out.send(std::mem::replace(&mut u.buf, out.buffer()))?;
        sent_shape = new_shape.or(sent_shape);
        if motion_due {
            motion_told = Some(hidden);
        }
        win_key_told |= win_key_due;
        crate::trace::since("update", last_capture);
        prev.clear();
        prev.extend_from_slice(frame);
    }
}

#[cfg(all(test, target_os = "macos"))]
mod linktest;

#[cfg(test)]
mod tests {
    #[cfg(any(windows, target_os = "macos"))]
    use std::sync::{Arc, Mutex};

    #[test]
    fn capture_failure_refuses_before_success() {
        let reason = "이 Mac의 화면 캡처를 시작하지 못했습니다";
        let mut wire = Vec::new();
        let result = super::capture_before_auth::<()>(&mut wire, 8, || Err(reason.into())).unwrap();
        assert!(result.is_none());
        assert_eq!(u32::from_be_bytes(wire[..4].try_into().unwrap()), 1);
        let n = u32::from_be_bytes(wire[4..8].try_into().unwrap()) as usize;
        assert_eq!(&wire[8..], reason.as_bytes());
        assert_eq!(wire.len(), 8 + n);
        wire.clear();
        assert!(super::capture_before_auth::<()>(&mut wire, 3, || Err(reason.into())).unwrap().is_none());
        assert_eq!(wire, 1u32.to_be_bytes());
        wire.clear();
        assert_eq!(super::capture_before_auth(&mut wire, 8, || Ok(42)).unwrap(), Some(42));
        assert!(wire.is_empty(), "success is sent only after preparation returns");
    }

    /// A wrong password gets a refusal and nothing else: no picture, no place among the viewers.
    #[test]
    fn nothing_follows_a_refused_password() {
        use super::*;
        let cfg = Config { port: 0, password: "right-password".into(), ask: false, trust_near: false, cmd_as_ctrl: false, view_only: false, local_only: true };
        let peer: SocketAddr = "192.0.2.77:5000".parse().unwrap();
        for minor in [8u8, 3] {
            let l = TcpListener::bind("127.0.0.1:0").unwrap();
            let mut c = TcpStream::connect(l.local_addr().unwrap()).unwrap();
            c.set_read_timeout(Some(Duration::from_secs(20))).unwrap();
            let served = l.accept().unwrap().0;
            let cfg = cfg.clone();
            let t = std::thread::spawn(move || serve_viewer(served, peer, &cfg, &AtomicBool::new(false), None));
            let _: [u8; 12] = rd(&mut c).unwrap();
            c.write_all(format!("RFB 003.00{minor}\n").as_bytes()).unwrap();
            if minor == 8 {
                assert_eq!(rd::<2>(&mut c).unwrap(), [1, 2], "only the password login is offered");
                c.write_all(&[2]).unwrap();
            } else {
                assert_eq!(rd::<4>(&mut c).unwrap(), [0, 0, 0, 2]);
            }
            let challenge: [u8; 16] = rd(&mut c).unwrap();
            c.write_all(&vnc_response(&challenge, "wrong-password")).unwrap();
            assert_eq!(rd::<4>(&mut c).unwrap(), [0, 0, 0, 1], "refused");
            let mut rest = Vec::new();
            let _ = c.read_to_end(&mut rest);
            let why: &[u8] = if minor == 8 { b"\0\0\0\x15Authentication failed" } else { b"" };
            assert_eq!(rest, why, "something followed the refusal");
            let _ = t.join().unwrap();
            assert!(!viewers().iter().any(|v| v.peer == "192.0.2.77"), "listed as a viewer");
        }
    }

    /// A viewer that may only watch: its keys, clicks, movement and clipboard are read and
    /// dropped, whatever it sends.
    #[cfg(windows)]
    #[test]
    fn a_view_only_viewer_controls_nothing() {
        use super::*;
        let run = |view_only: bool| {
            let l = TcpListener::bind("127.0.0.1:0").unwrap();
            let mut c = TcpStream::connect(l.local_addr().unwrap()).unwrap();
            let served = l.accept().unwrap().0;
            let mut sent = vec![4, 1, 0, 0, 0, 0, 0, b'a', 4, 0, 0, 0, 0, 0, 0, b'a']; // a key
            sent.extend([5, 1, 0, 9, 0, 9, 5, 0, 0, 9, 0, 9]); // a click
            sent.extend([MSG_RELATIVE_POINTER, 1, 0, 5, 0, 5, MSG_RELATIVE_POINTER, 0, 0, 5, 0, 5]);
            if view_only {
                sent.extend([6, 0, 0, 0, 0, 0, 0, 5]);
                sent.extend(b"stray");
            }
            c.write_all(&sent).unwrap();
            drop(c);
            let steer = Steer::default();
            crate::share::SENT.with(|s| s.borrow_mut().clear());
            let mut input = platform::Input::new(false, view_only);
            let _ = read_client(BufReader::new(served), &channel().0, &mut input, view_only, &steer);
            input.release_all();
            let steered = steer.lock().unwrap().is_some();
            (crate::share::SENT.with(|s| s.take().len()), steered)
        };
        let clip = platform::clipboard_seq();
        assert_eq!(run(true), (0, false));
        assert_eq!(platform::clipboard_seq(), clip, "its text reached this PC's clipboard");
        let (inputs, steered) = run(false);
        assert!(inputs >= 6 && steered, "the same messages do count from one that may control: {inputs}");
    }

    /// Nor does it get this machine's clipboard, or have its own asked for.
    #[test]
    fn a_view_only_viewer_gets_no_clipboard() {
        use super::*;
        let ask = |flags: u32| on_clip(&flags.to_be_bytes(), true);
        assert_eq!(ask(CLIP_REQUEST | CLIP_TEXT), None);
        assert_eq!(ask(CLIP_NOTIFY | CLIP_TEXT), None);
        assert_eq!(ask(CLIP_PROVIDE | CLIP_TEXT), None);
        assert_eq!(ask(CLIP_PEEK), Some(clip_msg(CLIP_NOTIFY, &[])), "says it has none");
        assert_eq!(on_clip(&(CLIP_NOTIFY | CLIP_TEXT).to_be_bytes(), false), Some(clip_msg(CLIP_REQUEST | CLIP_TEXT, &[])));
    }

    /// The question about a viewer goes away once it left, not while it waits (or has sent
    /// something already); looking takes nothing from it.
    #[test]
    fn a_viewer_that_left_is_noticed() {
        use super::*;
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let mut viewer = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (mut c, _) = listener.accept().unwrap();
        c.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        assert!(!hung_up(&c), "waiting");
        viewer.write_all(&[7]).unwrap();
        assert_eq!(c.peek(&mut [0u8]).unwrap(), 1);
        assert!(!hung_up(&c), "it spoke early");
        assert_eq!(rd::<1>(&mut c).unwrap(), [7]);
        drop(viewer);
        let end = Instant::now() + Duration::from_secs(5);
        while !hung_up(&c) {
            assert!(Instant::now() < end, "it left unnoticed");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// A viewer waits for the person at the PC longer than for a server that says nothing.
    #[test]
    fn a_slow_yes_at_the_pc_still_connects() {
        use super::*;
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        let host = std::thread::spawn(move || {
            let (mut c, _) = listener.accept().unwrap();
            c.write_all(b"RFB 003.008\n").unwrap();
            let _: [u8; 12] = rd(&mut c).unwrap();
            c.write_all(&[1, 2]).unwrap();
            let _: [u8; 1] = rd(&mut c).unwrap();
            c.write_all(&[0; 16]).unwrap();
            let _: [u8; 16] = rd(&mut c).unwrap();
            std::thread::sleep(Duration::from_secs(21)); // the person comes back and says yes
            let mut m = 0u32.to_be_bytes().to_vec();
            m.extend_from_slice(&[0, 8, 0, 8]);
            m.extend_from_slice(&PIXEL_FORMAT);
            m.extend_from_slice(&2u32.to_be_bytes());
            m.extend_from_slice(b"PC");
            let _ = c.write_all(&m);
        });
        let raw = crate::rfb::open(&addr, &crate::rfb::Creds { user: String::new(), pass: "fixture".into() });
        assert_eq!(raw.map(|r| r.name).map_err(|e| e.to_string()), Ok("PC".into()));
        host.join().unwrap();
    }

    /// A copy made while another program had the clipboard open is offered at the next look;
    /// one without text (a picture) is looked at once.
    #[test]
    fn a_copy_that_could_not_be_read_is_offered_later() {
        use super::*;
        let mut seen = 1;
        assert_eq!(clip_changed(&mut seen, 1, || panic!("nothing changed")), None);
        assert_eq!(clip_changed(&mut seen, 2, || Err(ClipBusy)), None);
        assert_eq!(clip_changed(&mut seen, 2, || Ok(Some("copied".into()))).as_deref(), Some("copied"));
        assert_eq!(clip_changed(&mut seen, 2, || panic!("already offered")), None);
        assert_eq!(clip_changed(&mut seen, 3, || Ok(None)), None);
        assert_eq!(clip_changed(&mut seen, 3, || panic!("it has no text")), None);
    }

    /// A client that sends its login a byte at a time is dropped at the login's deadline.
    #[test]
    fn a_dripping_login_is_dropped() {
        use super::*;
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let mut client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (mut server, _) = listener.accept().unwrap();
        let dripping = std::thread::spawn(move || {
            for _ in 0..100 {
                if client.write_all(b"R").is_err() { return }
                std::thread::sleep(Duration::from_millis(200));
            }
        });
        let started = Instant::now();
        let read = rd_by::<200>(&mut server, started + Duration::from_secs(1));
        assert!(matches!(read.unwrap_err().kind(), io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock));
        assert!(started.elapsed() < Duration::from_secs(10), "each byte bought more time");
        drop(server);
        dripping.join().unwrap();
    }

    /// The real login: a wrong password is refused with its reason and never reaches the screen.
    #[test]
    fn a_wrong_password_is_refused() {
        use super::*;
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        let gate = Gate::new(1, 1);
        let place = gate.enter([127, 0, 0, 1].into());
        let server = std::thread::spawn(move || {
            let (s, peer) = listener.accept().unwrap();
            let cfg = Config { port: 0, password: "right-password".into(), ask: false, trust_near: false, cmd_as_ctrl: false, view_only: false, local_only: true };
            serve_viewer(s, peer, &cfg, &AtomicBool::new(false), place)
        });
        let error = crate::rfb::open(&addr, &crate::rfb::Creds { user: String::new(), pass: "wrong".into() }).err().expect("a wrong password opened the screen");
        assert_eq!(crate::rfb::classify(&error), "auth");
        server.join().unwrap().unwrap();
        assert!(gate.enter([127, 0, 0, 1].into()).is_some(), "its place was not given back");
    }

    #[test]
    fn capture_refusals_reach_rfb_client_with_a_clean_reason() {
        use super::*;
        use crate::rfb::SCREEN_RECORDING_DENIED;
        let reason = "화면 캡처를 시작하지 못했습니다";
        for status in [1, SCREEN_RECORDING_DENIED] {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = listener.local_addr().unwrap().to_string();
            let worker = std::thread::spawn(move || {
                let (mut socket, _) = listener.accept().unwrap();
                socket.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
                socket.write_all(b"RFB 003.008\n").unwrap();
                assert_eq!(rd::<12>(&mut socket).unwrap(), *b"RFB 003.008\n");
                socket.write_all(&[1, 2]).unwrap();
                assert_eq!(rd::<1>(&mut socket).unwrap(), [2]);
                let challenge = [7; 16];
                socket.write_all(&challenge).unwrap();
                assert_eq!(rd::<16>(&mut socket).unwrap(), vnc_response(&challenge, "fixture"));
                write_security_failure(&mut socket, 8, status, reason).unwrap();
            });
            let error = crate::rfb::open(&addr, &crate::rfb::Creds { user: String::new(), pass: "fixture".into() }).err().expect("capture must refuse");
            assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
            assert_eq!(error.to_string(), reason);
            assert_eq!(crate::rfb::classify(&error) == "hp_screen_denied", status == SCREEN_RECORDING_DENIED);
            worker.join().unwrap();
        }
        let mut old_wire = Vec::new();
        write_security_failure(&mut old_wire, 7, SCREEN_RECORDING_DENIED, reason).unwrap();
        assert_eq!(old_wire, 1u32.to_be_bytes(), "RFB 3.7 keeps the standard failure result");
    }

    /// Korean text survives the Extended Clipboard both ways (Provide is what noVNC parses),
    /// and the viewer's Notify is answered with a Request.
    #[test]
    fn extended_clipboard_text() {
        use super::*;
        let m = clip_provide("안녕 Itda\r\n둘째 줄");
        assert_eq!(&m[..4], &[3, 0, 0, 0]);
        assert_eq!(i32::from_be_bytes(m[4..8].try_into().unwrap()), -((m.len() - 8) as i32));
        assert_eq!(u32::from_be_bytes(m[8..12].try_into().unwrap()), CLIP_PROVIDE | CLIP_TEXT);
        assert_eq!(clip_text(&m[12..]).as_deref(), Some("안녕 Itda\n둘째 줄"));
        let notify = (CLIP_NOTIFY | CLIP_TEXT).to_be_bytes();
        assert_eq!(on_clip(&notify, false), Some(clip_msg(CLIP_REQUEST | CLIP_TEXT, &[])));
        assert_eq!(on_clip(&notify, true), None);
        assert_eq!(on_clip(&(CLIP_CAPS | CLIP_TEXT).to_be_bytes(), false), None);
        // What the bundled noVNC actually sends (full flush, no zlib trailer), with emoji.
        let novnc = include_bytes!("../tests/fixtures/novnc-clipboard-provide.bin");
        assert_eq!(u32::from_be_bytes(novnc[8..12].try_into().unwrap()), CLIP_PROVIDE | CLIP_TEXT);
        assert_eq!(clip_text(&novnc[12..]).as_deref(), Some("클라이언트 🌍\n두 번째"));
        // Cut short: not all of the declared text.
        assert_eq!(clip_text(&novnc[12..novnc.len() - 12]), None);
    }

    /// Real VideoToolbox -> production pump -> TCP -> independent ZRLE solid-tile reader.
    /// Opt-in: no screen capture, input, permissions or production listener involved.
    /// ITDA_REFINE_DIMS=3840x2160 cargo test --release fixed_frame_refines -- --ignored --nocapture
    #[cfg(target_os = "macos")]
    #[test]
    #[ignore]
    fn fixed_frame_refines_losslessly_after_video() {
        use super::*;
        let dims = std::env::var("ITDA_REFINE_DIMS").unwrap_or_else(|_| "1920x1080".into());
        let (w, h) = dims.split_once('x').unwrap();
        let (w, h): (usize, usize) = (w.parse().unwrap(), h.parse().unwrap());
        assert!((16..=4096).contains(&w) && (16..=4096).contains(&h));
        let frame: Vec<u32> = (0..w*h).map(|i| if (i % w / 64 + i / w / 64) % 2 == 0 { 0xffffff } else { 0x202020 }).collect();
        let cap = Mutex::new(platform::fixed_capture(w, h, frame.clone()));
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let mut client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        client.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let (socket, _) = listener.accept().unwrap();
        let (tx, rx) = channel();
        let worker = std::thread::spawn(move || {
            let out = Outbox::new(socket).unwrap();
            pump(&out, &rx, &AtomicBool::new(false), &cap, (w, h), &AtomicBool::new(false), true, &Default::default(), sound_waker(channel().0)).unwrap();
        });
        tx.send(Msg::Encodings(vec![ENC_H264, ENC_ZRLE])).unwrap();
        tx.send(Msg::Request { incremental: false }).unwrap();
        let read = |c: &mut TcpStream| {
            let mut header = [0; 4]; c.read_exact(&mut header).unwrap();
            assert_eq!(header[0], 0);
            let count = u16::from_be_bytes([header[2], header[3]]);
            let mut rects = Vec::new();
            for _ in 0..count {
                let mut r = [0; 12]; c.read_exact(&mut r).unwrap();
                let enc = i32::from_be_bytes(r[8..12].try_into().unwrap());
                assert!(enc == ENC_H264 || enc == ENC_ZRLE);
                let mut len = [0; 4]; c.read_exact(&mut len).unwrap();
                let len = u32::from_be_bytes(len) as usize; assert!(len < 64*1024*1024);
                if enc == ENC_H264 { let mut flags = [0; 4]; c.read_exact(&mut flags).unwrap(); }
                let mut bytes = vec![0; len]; c.read_exact(&mut bytes).unwrap();
                rects.push((r, enc, bytes));
            }
            rects
        };
        let video = read(&mut client);
        assert_eq!(video.len(), 1); assert_eq!(video[0].1, ENC_H264);
        let last_video = Instant::now();
        tx.send(Msg::Request { incremental: true }).unwrap();
        let exact = read(&mut client);
        let delay = last_video.elapsed();
        let (mut area, mut bytes) = (0, 0);
        let mut z = flate2::Decompress::new(true);
        for (r, enc, payload) in exact {
            assert_eq!(enc, ENC_ZRLE);
            let u16_at = |i| u16::from_be_bytes([r[i], r[i+1]]) as usize;
            let (x, y, rw, rh) = (u16_at(0), u16_at(2), u16_at(4), u16_at(6));
            let mut raw = Vec::with_capacity(rw*rh*4+4096);
            z.decompress_vec(&payload, &mut raw, flate2::FlushDecompress::Sync).unwrap();
            let mut at = 0;
            for ty in (0..rh).step_by(64) { for tx in (0..rw).step_by(64) {
                assert_eq!(raw[at], 1, "expected independent solid-tile representation");
                let v = (frame[(y+ty)*w+x+tx] & 255) as u8;
                assert_eq!(&raw[at+1..at+4], &[v, v, v]); at += 4;
            }}
            assert_eq!(at, raw.len()); area += rw*rh; bytes += payload.len();
        }
        assert_eq!(area, w*h, "refinement covers every framebuffer pixel");
        assert!(delay >= REFINE.saturating_sub(Duration::from_millis(20)) && delay < REFINE+Duration::from_secs(2), "{delay:?}");
        tx.send(Msg::Gone).unwrap(); worker.join().unwrap();
        println!("refine {w}x{h}: received after {:.2} ms; {bytes} compressed bytes; {area} exact pixels", delay.as_secs_f64()*1000.);
    }

    /// Real VideoToolbox through the pump: a viewer that scales video gets a 1080p screen as
    /// a 1440x810 picture (its 4.1 Mbit/s budget) in a full-screen rectangle that resets the
    /// decoder; one that doesn't gets the screen's size.
    #[cfg(target_os = "macos")]
    #[test]
    fn scaled_video_for_viewers_that_scale() {
        use super::*;
        let half = crate::enc::ENC_ITDA_VIEW_SCALE + 500;
        for ((w, h), encs, picture) in [
            ((1920, 1080), vec![ENC_H264, ENC_ITDA_SCALED_VIDEO, ENC_ZRLE], (1440, 810)),
            ((1920, 1080), vec![ENC_H264, ENC_ZRLE], (1920, 1080)),
            // Shown at half size: no larger than that.
            ((1920, 1080), vec![ENC_H264, ENC_ITDA_SCALED_VIDEO, ENC_ZRLE, half], (960, 540)),
            // Wider than an encoder takes: the picture isn't.
            ((5120, 1440), vec![ENC_H264, ENC_ITDA_SCALED_VIDEO, ENC_ZRLE], (3840, 1080)),
        ] {
            let frame: Vec<u32> = (0..w * h).map(|i| if (i % w / 64 + i / w / 64) % 2 == 0 { 0xffffff } else { 0x202020 }).collect();
            let cap = Mutex::new(platform::fixed_capture(w, h, frame.clone()));
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let mut c = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
            c.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            let (socket, _) = listener.accept().unwrap();
            let (tx, rx) = channel();
            let worker = std::thread::spawn(move || {
                let out = Outbox::new(socket).unwrap();
                pump(&out, &rx, &AtomicBool::new(false), &cap, (w, h), &AtomicBool::new(false), true, &Default::default(), sound_waker(channel().0)).unwrap();
            });
            tx.send(Msg::Encodings(encs)).unwrap();
            tx.send(Msg::Request { incremental: false }).unwrap();
            let mut header = [0; 4];
            c.read_exact(&mut header).unwrap();
            assert_eq!((header[0], u16::from_be_bytes([header[2], header[3]])), (0, 1));
            let mut r = [0; 20];
            c.read_exact(&mut r).unwrap();
            let at = |i: usize| u16::from_be_bytes([r[i], r[i + 1]]) as usize;
            assert_eq!((at(0), at(2), at(4), at(6)), (0, 0, w, h), "the rectangle is the whole screen");
            assert_eq!(i32::from_be_bytes(r[8..12].try_into().unwrap()), ENC_H264);
            assert_eq!(u32::from_be_bytes(r[16..20].try_into().unwrap()), crate::enc::H264_RESET);
            let mut data = vec![0; u32::from_be_bytes(r[12..16].try_into().unwrap()) as usize];
            c.read_exact(&mut data).unwrap();
            assert_eq!(crate::h264_mac::tests::sps_size(&data), Some(picture));
            tx.send(Msg::Gone).unwrap();
            worker.join().unwrap();
        }
    }

    /// Real VideoToolbox through the pump: a screen that stands still apart from a small spot
    /// that keeps changing faster than REFINE (a blinking caret, a clock, a spinner) must not
    /// stay a scaled, lossy video picture. The spot goes out losslessly, and the lossy picture
    /// the last real motion left gets its lossless repaint.
    #[cfg(target_os = "macos")]
    #[test]
    fn small_changes_keep_the_picture_sharp() {
        use super::*;
        use std::sync::Arc;
        let (w, h) = (1920, 1080);
        let checker = |i: usize, flip: bool| if ((i % w / 64 + i / w / 64) % 2 == 0) != flip { 0xffffff } else { 0x202020 };
        let still: Vec<u32> = (0..w * h).map(|i| checker(i, true)).collect();
        let cap = Arc::new(Mutex::new(platform::fixed_capture(w, h, (0..w * h).map(|i| checker(i, false)).collect())));
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let mut c = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        c.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let (socket, _) = listener.accept().unwrap();
        let (tx, rx) = channel();
        let pumped = cap.clone();
        let worker = std::thread::spawn(move || {
            let out = Outbox::new(socket).unwrap();
            pump(&out, &rx, &AtomicBool::new(false), &pumped, (w, h), &AtomicBool::new(false), true, &Default::default(), sound_waker(channel().0)).unwrap();
        });
        // One update: (encoding, x, y, w, h) of each rectangle.
        let read = |c: &mut TcpStream| {
            let mut header = [0; 4];
            c.read_exact(&mut header).unwrap();
            assert_eq!(header[0], 0);
            (0..u16::from_be_bytes([header[2], header[3]])).map(|_| {
                let mut r = [0; 16];
                c.read_exact(&mut r).unwrap();
                let at = |i: usize| u16::from_be_bytes([r[i], r[i + 1]]) as usize;
                let enc = i32::from_be_bytes(r[8..12].try_into().unwrap());
                assert!(enc == ENC_H264 || enc == ENC_ZRLE, "{enc}");
                let len = u32::from_be_bytes(r[12..16].try_into().unwrap()) as usize + if enc == ENC_H264 { 4 } else { 0 };
                let mut data = vec![0; len];
                c.read_exact(&mut data).unwrap();
                (enc, at(0), at(2), at(4), at(6))
            }).collect::<Vec<_>>()
        };
        tx.send(Msg::Encodings(vec![ENC_H264, ENC_ITDA_SCALED_VIDEO, ENC_ZRLE])).unwrap();
        tx.send(Msg::Request { incremental: false }).unwrap();
        assert_eq!(read(&mut c)[0].0, ENC_H264);
        // Real motion: the whole screen changes once, as video.
        cap.lock().unwrap().set_pixels(still.clone());
        tx.send(Msg::Request { incremental: true }).unwrap();
        assert_eq!(read(&mut c)[0].0, ENC_H264);
        // Then only a caret blinks, every 200 ms, for 3 s.
        let blinking = Arc::new(AtomicBool::new(true));
        let blinker = {
            let (cap, blinking, still) = (cap.clone(), blinking.clone(), still.clone());
            std::thread::spawn(move || {
                let mut on = false;
                while blinking.load(Relaxed) {
                    std::thread::sleep(Duration::from_millis(200));
                    on = !on;
                    let mut p = still.clone();
                    for y in 500..524 {
                        p[y * w + 900..y * w + 902].fill(if on { 0 } else { still[y * w + 900] });
                    }
                    cap.lock().unwrap().set_pixels(p);
                }
            })
        };
        let started = Instant::now();
        let (mut videos, mut exact_area) = (0, 0);
        while started.elapsed() < Duration::from_secs(3) {
            tx.send(Msg::Request { incremental: true }).unwrap();
            for (enc, _, _, rw, rh) in read(&mut c) {
                if enc == ENC_H264 {
                    videos += 1;
                    exact_area = 0;
                } else {
                    exact_area += rw * rh;
                }
            }
        }
        blinking.store(false, Relaxed);
        blinker.join().unwrap();
        tx.send(Msg::Gone).unwrap();
        worker.join().unwrap();
        println!("blinking caret: {videos} video frames, {exact_area} exact pixels since the last");
        assert_eq!(videos, 0, "the caret went out as video, blurring the whole screen");
        assert!(exact_area >= w * h, "the motion's lossy picture was never repainted: {exact_area}");
    }

    /// A viewer on the other end of a real pump, encoder and socket, which
    /// asks for one update at a time: what arrives depends only on the pictures shown.
    #[cfg(any(windows, target_os = "macos"))]
    struct Watcher {
        w: usize,
        h: usize,
        cap: Arc<Mutex<super::platform::Capture>>,
        tx: super::Sender<super::Msg>,
        socket: super::TcpStream,
        worker: Option<std::thread::JoinHandle<()>>,
        z: flate2::Decompress,
        /// The viewer's picture (None: painted by video, so not known exactly).
        shown: Vec<Option<u32>>,
        /// The last update's lossless rectangles as they came, and their area.
        exact: Vec<u8>,
        area: usize,
    }

    /// One rectangle: a video one's flags and picture size, a lossless one's compressed bytes.
    #[cfg(any(windows, target_os = "macos"))]
    #[cfg_attr(windows, allow(dead_code))]
    #[derive(Debug)]
    enum Got {
        Video { at: [usize; 4], flags: u32, picture: Option<(usize, usize)> },
        Exact { at: [usize; 4], bytes: Vec<u8> },
    }

    #[cfg(any(windows, target_os = "macos"))]
    impl Watcher {
        fn new(w: usize, h: usize, first: Vec<u32>, run_pump: impl FnOnce(super::Outbox, super::Receiver<super::Msg>, Arc<Mutex<super::platform::Capture>>) + Send + 'static) -> Watcher {
            use super::*;
            let cap = Arc::new(Mutex::new(platform::fixed_capture(w, h, first)));
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let socket = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
            socket.set_read_timeout(Some(Duration::from_secs(20))).unwrap();
            let served = listener.accept().unwrap().0;
            let (tx, rx) = channel();
            let pumped = cap.clone();
            let worker = Some(std::thread::spawn(move || run_pump(Outbox::new(served).unwrap(), rx, pumped)));
            tx.send(Msg::Encodings(vec![ENC_H264, ENC_ITDA_SCALED_VIDEO, ENC_ZRLE])).unwrap();
            Watcher { w, h, cap, tx, socket, worker, z: flate2::Decompress::new(true), shown: vec![None; w * h], exact: Vec::new(), area: 0 }
        }

        /// Show `px` (or the same picture still) and take the next update.
        fn next(&mut self, px: Option<&[u32]>, incremental: bool) -> Vec<Got> {
            use super::*;
            if let Some(px) = px {
                self.cap.lock().unwrap().set_pixels(px.to_vec());
            }
            self.tx.send(Msg::Request { incremental }).unwrap();
            let mut header = [0; 4];
            self.socket.read_exact(&mut header).unwrap();
            assert_eq!(header[0], 0);
            (self.exact, self.area) = (Vec::new(), 0);
            (0..u16::from_be_bytes([header[2], header[3]])).map(|_| self.rect()).collect()
        }

        /// `next`: was there video in it?
        fn video(&mut self, px: Option<&[u32]>, incremental: bool) -> bool {
            self.next(px, incremental).iter().any(|g| matches!(g, Got::Video { .. }))
        }

        /// Whether the picture is losslessly `px`.
        fn shows(&self, px: &[u32]) -> bool {
            self.off(px) == (0, 0)
        }

        fn rect(&mut self) -> Got {
            use super::*;
            let mut msg = vec![0; 16];
            self.socket.read_exact(&mut msg).unwrap();
            let u = |i: usize| u16::from_be_bytes([msg[i], msg[i + 1]]) as usize;
            let at = [u(0), u(2), u(4), u(6)];
            let [x, y, w, h] = at;
            let len = u32::from_be_bytes(msg[12..16].try_into().unwrap()) as usize;
            if i32::from_be_bytes(msg[8..12].try_into().unwrap()) == ENC_H264 {
                let (mut flags, mut data) = ([0; 4], vec![0; len]);
                self.socket.read_exact(&mut flags).unwrap();
                self.socket.read_exact(&mut data).unwrap();
                (y..y + h).for_each(|r| self.shown[r * self.w + x..][..w].fill(None));
                #[cfg(target_os = "macos")]
                let picture = crate::h264_mac::tests::sps_size(&data);
                #[cfg(windows)]
                let picture = None;
                return Got::Video { at, flags: u32::from_be_bytes(flags), picture };
            }
            msg.resize(16 + len, 0);
            self.socket.read_exact(&mut msg[16..]).unwrap();
            let (.., px) = crate::enc::tests::decode(&msg, &mut self.z, 3, &mut [false; 256]);
            for (i, p) in px.iter().enumerate() {
                self.shown[(y + i / w) * self.w + x + i % w] = Some(u32::from_le_bytes([p[0], p[1], p[2], 0]));
            }
            self.exact.extend_from_slice(&msg);
            self.area += w * h;
            Got::Exact { at, bytes: msg.split_off(16) }
        }

        /// Ask for this rectangle again, as the app viewer's liveness probe does (`request`).
        fn refresh(&mut self, [x, y, w, h]: [u16; 4]) {
            use super::*;
            let mut b = [0; 9];
            for (i, v) in [x, y, w, h].into_iter().enumerate() {
                b[1 + 2 * i..][..2].copy_from_slice(&v.to_be_bytes());
            }
            let msg = request(&b);
            assert!(matches!(msg, Msg::Refresh { .. }), "taken as a request for the whole screen");
            self.tx.send(msg).unwrap();
            let mut header = [0; 4];
            self.socket.read_exact(&mut header).unwrap();
            assert_eq!(header, [0, 0, 0, 1]);
            (self.exact, self.area) = (Vec::new(), 0);
            assert!(matches!(self.rect(), Got::Exact { .. }), "answered with video");
            assert_eq!(self.area, w as usize * h as usize);
        }

        /// How many pixels aren't losslessly `px`, and how many of those are wrong rather than
        /// painted by video.
        fn off(&self, px: &[u32]) -> (usize, usize) {
            let off = |wrong: bool| self.shown.iter().zip(px).filter(|&(s, p)| s.map_or(!wrong, |s| s != p & 0xffffff)).count();
            (off(false), off(true))
        }
    }

    #[cfg(any(windows, target_os = "macos"))]
    impl Drop for Watcher {
        fn drop(&mut self) {
            let _ = self.tx.send(super::Msg::Gone);
            let ended = self.worker.take().unwrap().join();
            assert!(std::thread::panicking() || ended.is_ok(), "the pump failed");
        }
    }

    /// A page of text-like marks, moved down by `scroll` rows.
    #[cfg(any(windows, target_os = "macos"))]
    fn page(w: usize, h: usize, scroll: usize) -> Vec<u32> {
        (0..w * h).map(|i| {
            let (x, y) = (i % w, i / w + scroll);
            if y % 20 < 12 && (x / 3 * 7 + y / 4 * 5 + y / 20 * 11) % 5 < 2 { 0x202020 } else { 0xf8f8f8 }
        }).collect()
    }

    /// `page` with a photo-like patch (colours that depend on `seed`) at x, y, w, h.
    #[cfg(any(windows, target_os = "macos"))]
    fn with_patch(page: &[u32], stride: usize, [x, y, w, h]: [usize; 4], seed: u32) -> Vec<u32> {
        let mut px = page.to_vec();
        let mut s = seed;
        for r in y..y + h {
            for p in &mut px[r * stride + x..][..w] {
                s = s.wrapping_mul(1664525).wrapping_add(1013904223);
                *p = s >> 8;
            }
        }
        px
    }

    #[cfg(any(windows, target_os = "macos"))]
    fn watch(w: usize, h: usize, first: Vec<u32>) -> Watcher {
        use super::*;
        Watcher::new(w, h, first, move |out, rx, cap| {
            pump(&out, &rx, &AtomicBool::new(false), &cap, (w, h), &AtomicBool::new(false), true, &Default::default(), sound_waker(channel().0)).unwrap();
        })
    }

    /// Right after motion a photo appears (few tiles, but too many bytes to send losslessly, so
    /// video), then a spot in the photo changes. The photo's size must be known before any of it
    /// enters the viewer's zlib stream: compressed and then dropped, it left the viewer unable
    /// to read, or misreading, the lossless rectangles that followed. `begun`: with a still
    /// repaint before; without one the stream's own header was in what got dropped.
    /// `refresh`: the viewer asks for a tile of the photo again before the spot changes.
    #[cfg(any(windows, target_os = "macos"))]
    fn photo_then_spot(begun: bool, refresh: bool) {
        let (w, h) = (1920, 1080);
        let still = page(w, h, 0);
        // Once in time, on a new connection each try. On a machine that takes longer than REFINE
        // the photo or the spot is part of a repaint of the whole screen, which can look right even
        // with bytes missing before it: that try shows nothing.
        let in_time = (1..10).any(|seed| {
            let moved = with_patch(&still, w, [256, 256, 384, 256], seed);
            let photo = with_patch(&moved, w, [1280, 640, 256, 128], seed + 100);
            let spot = with_patch(&photo, w, [1504, 732, 2, 16], 5);
            let mut v = watch(w, h, still.clone());
            if !v.video(None, false) {
                return false;
            }
            if begun {
                v.video(None, true);
                assert!(v.shows(&still));
            }
            if !v.video(Some(&moved), true) || !v.video(Some(&photo), true) {
                return false;
            }
            if refresh {
                // The photo's last tile: the last of what was dropped, and where the spot will be.
                v.refresh([1472, 704, 64, 64]);
                let exact = |y: usize| (y * w + 1472..y * w + 1536).all(|i| v.shown[i] == Some(photo[i]));
                assert!((704..768).all(exact), "the tile asked for came out wrong");
            }
            assert!(!v.video(Some(&spot), true), "a spot is no video");
            if v.area != 64 * 64 {
                assert_eq!(v.area, w * h, "neither the spot's tile nor a repaint");
                return false;
            }
            // (Before the repaint covers it.)
            assert!(v.shown.iter().zip(&spot).all(|(s, p)| s.is_none_or(|s| s == *p)), "the spot's tile came out wrong");
            v.video(None, true);
            assert!(v.shows(&spot), "the still picture is exact");
            true
        });
        assert!(in_time, "too slow a machine to test anything: every try took longer than REFINE, or its encoder gave no picture");
    }

    /// The app viewer's liveness probe (one pixel, non-incremental) on a still, exact picture:
    /// that pixel comes back and nothing else, no video and no repaint of the screen.
    #[cfg(any(windows, target_os = "macos"))]
    #[test]
    fn a_probe_of_a_still_screen_does_not_blur_it() {
        use super::*;
        let (w, h) = (1280, 720);
        let still = page(w, h, 0);
        let mut v = watch(w, h, still.clone());
        v.next(None, false);
        v.next(None, true);
        assert!(v.shows(&still), "the still picture is exact");
        let probe = |x: u16| {
            let mut b = [0u8; 9];
            b[1..3].copy_from_slice(&x.to_be_bytes());
            (b[6], b[8]) = (1, 1);
            request(&b)
        };
        for x in [0, 700] {
            v.tx.send(probe(x)).unwrap();
            let mut header = [0; 4];
            v.socket.read_exact(&mut header).unwrap();
            assert_eq!(header, [0, 0, 0, 1]);
            v.area = 0;
            assert!(matches!(v.rect(), Got::Exact { .. }), "a probe was answered with video");
            assert_eq!(v.area, 1);
        }
        assert!(v.shows(&still));
        // Nothing follows, past the still repaint's delay; and the stream still reads.
        v.tx.send(Msg::Request { incremental: true }).unwrap();
        v.socket.set_read_timeout(Some(REFINE * 3)).unwrap();
        let more = v.socket.read(&mut [0; 1]).map_err(|e| e.kind());
        assert!(matches!(more, Err(io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut)), "a probe caused more: {more:?}");
        // The whole screen, and an incremental request, are still taken as before.
        assert!(matches!(request(&[0, 0, 0, 0, 0, 5, 0, 2, 208]), Msg::Request { incremental: false }));
        assert!(matches!(request(&[1, 0, 0, 0, 0, 0, 1, 0, 1]), Msg::Request { incremental: true }));
        v.socket.set_read_timeout(Some(Duration::from_secs(20))).unwrap();
        let spot = with_patch(&still, w, [640, 320, 2, 16], 5);
        v.cap.lock().unwrap().set_pixels(spot.clone());
        v.socket.read_exact(&mut [0; 4]).unwrap();
        v.rect();
        assert!(v.shows(&spot), "the lossless stream broke after a probe");
    }

    #[cfg(any(windows, target_os = "macos"))]
    #[test]
    fn a_photo_sent_as_video_leaves_the_lossless_stream_whole() {
        photo_then_spot(true, false);
    }

    /// A tile the viewer asks for again goes through the same stream, between the two.
    #[cfg(any(windows, target_os = "macos"))]
    #[test]
    fn a_tile_asked_for_after_a_photo_sent_as_video_is_right() {
        photo_then_spot(true, true);
    }

    #[cfg(any(windows, target_os = "macos"))]
    #[test]
    fn a_photo_sent_before_any_lossless_update_does_too() {
        photo_then_spot(false, false);
    }

    /// Small changes take the bytes they always did: exactly what one encoder, given only what
    /// the viewer got, makes of them.
    #[cfg(any(windows, target_os = "macos"))]
    #[test]
    fn small_changes_cost_no_more_than_their_own_bytes() {
        use super::*;
        let (w, h) = (1920, 1080);
        let mut prev = page(w, h, 0);
        let mut v = watch(w, h, prev.clone());
        let (mut enc, mut total, mut quick) = (Encoder::new(), 0, 0);
        let mut check = |v: &mut Watcher, prev: &[u32], next: &[u32]| {
            let mut u = Update::default();
            let all = v.area == w * h; // a still repaint
            enc.changes(&mut u, next, prev, w, h, all, |_, _, _, _| true, &PixelFormat::parse(&PIXEL_FORMAT), true).unwrap();
            assert!(v.exact == u.buf, "{} bytes, not {}", v.exact.len(), u.buf.len());
            total += u.buf.len();
            quick += usize::from(!all);
        };
        v.video(None, false);
        for round in 0..4 {
            let moved = with_patch(&page(w, h, 0), w, [256, 256, 384, 256], round);
            assert!(v.video(Some(&moved), true));
            prev = moved.clone();
            for i in 0..12 {
                // A caret, some text, a detailed icon: with the last one gone, up to 10 tiles
                // (the most there may be).
                let next = match i % 3 {
                    0 => with_patch(&moved, w, [900, 500, 2, 20], i),
                    1 => {
                        let (mut px, line) = (moved.clone(), page(w, h, i as usize));
                        (640..704).for_each(|y| px[y * w + 1280..][..256].copy_from_slice(&line[y * w + 1280..][..256]));
                        px
                    }
                    _ => with_patch(&moved, w, [1000, 100, 100, 60], i),
                };
                assert!(!v.video(Some(&next), true), "round {round}, change {i} went out as video");
                check(&mut v, &prev, &next);
                prev = next;
            }
            if !v.shows(&prev) {
                v.video(None, true);
                check(&mut v, &prev, &prev);
            }
            assert!(v.shows(&prev));
        }
        println!("{total} lossless bytes, {quick} small updates");
        assert!(quick >= 12, "too slow a machine to test anything: {quick}");
    }

    /// Right after motion, a few tiles change into something too detailed to send losslessly
    /// (a photo appears): they go out as video, and nothing of them may stay in the viewer's
    /// zlib stream. What was compressed and then dropped left the viewer misreading every
    /// lossless rectangle after it.
    #[cfg(any(windows, target_os = "macos"))]
    #[test]
    fn detail_sent_as_video_leaves_the_lossless_stream_whole() {
        use super::*;
        let (w, h) = (640, 360);
        if platform::video(w, h, w, h).is_none() {
            return eprintln!("skipped: no H.264 encoder here");
        }
        // 60 tiles, all different for each `n`; and `n`'s noise in the first 8: 98 KB.
        let plain = |n: usize| (0..w * h).map(|i| ((i % w / 16 + i / w / 16 + n) % 5) as u32 * 0x30_3030).collect::<Vec<u32>>();
        let noisy = |n: usize| {
            let (mut px, mut s) = (plain(n), n as u32);
            for p in (0..64).flat_map(|y| (0..512).map(move |x| y * w + x)) {
                s = s.wrapping_mul(1664525).wrapping_add(1013904223);
                px[p] = s >> 8;
            }
            px
        };
        let cap = std::sync::Arc::new(Mutex::new(platform::fixed_capture(w, h, plain(0))));
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let mut c = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        c.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let socket = listener.accept().unwrap().0;
        let (tx, rx) = channel();
        let pumped = cap.clone();
        let worker = std::thread::spawn(move || {
            let out = Outbox::new(socket).unwrap();
            pump(&out, &rx, &AtomicBool::new(false), &pumped, (w, h), &AtomicBool::new(false), true, &Default::default(), sound_waker(channel().0)).unwrap();
        });
        tx.send(Msg::Encodings(vec![ENC_H264, ENC_ZRLE])).unwrap();
        // The viewer: its one inflater, and its picture (None: painted by video).
        let (mut z, mut shown) = (flate2::Decompress::new(true), vec![None; w * h]);
        // Show `px` and take the next update: did it come as video, is the picture exact
        // now, and how much of it came losslessly?
        let mut next = |px: &[u32], incremental: bool| {
            cap.lock().unwrap().set_pixels(px.to_vec());
            tx.send(Msg::Request { incremental }).unwrap();
            let mut head = [0; 4];
            c.read_exact(&mut head).unwrap();
            let (mut video, mut area) = (false, 0);
            for _ in 0..u16::from_be_bytes([head[2], head[3]]) {
                let mut r = vec![0; 16];
                c.read_exact(&mut r).unwrap();
                let len = u32::from_be_bytes(r[12..].try_into().unwrap()) as usize;
                if i32::from_be_bytes(r[8..12].try_into().unwrap()) == ENC_H264 {
                    c.read_exact(&mut vec![0; 4 + len]).unwrap();
                    shown.fill(None);
                    video = true;
                    continue;
                }
                r.resize(16 + len, 0);
                c.read_exact(&mut r[16..]).unwrap();
                let (x, y, rw, _, got) = crate::enc::tests::decode(&r, &mut z, 3, &mut [false; 256]);
                area += got.len();
                for (i, p) in got.iter().enumerate() {
                    shown[(y + i / rw) * w + x + i % rw] = Some(u32::from_le_bytes([p[0], p[1], p[2], 0]));
                }
            }
            assert!(shown.iter().zip(px).all(|(s, p)| s.is_none_or(|s| s == *p)), "a lossless tile came out wrong");
            (video, shown.iter().zip(px).all(|(s, p)| *s == Some(*p)), area)
        };
        assert!(next(&plain(0), false).0);
        assert_eq!(next(&plain(0), true), (false, true, w * h), "the still repaint");
        // Once in time: on a machine that takes longer than REFINE the detail or the last change is
        // part of a repaint of the whole screen, which can look right even with bytes missing before
        // it: that try shows nothing.
        let in_time = (1..20).any(|n| {
            let px = noisy(n);
            // One pixel of the last noisy tile: its other pixels are what the stream just had.
            let mut last = px.clone();
            last[63 * w + 511] ^= 0xff_ffff;
            if !next(&plain(n), true).0 || !next(&px, true).0 {
                return false;
            }
            let (video, _, area) = next(&last, true);
            assert!(!video, "one tile is no video");
            if area != 64 * 64 {
                assert_eq!(area, w * h, "neither the changed tile nor a repaint");
                return false;
            }
            assert!(next(&last, true).1, "the still picture is exact");
            true
        });
        assert!(in_time, "too slow a machine to test anything: every try took longer than REFINE, or its encoder gave no picture");
        tx.send(Msg::Gone).unwrap();
        worker.join().unwrap();
    }

    /// Everything a viewer without region video gets, for a fixed course of pictures through
    /// every branch of the pump: compared with what the pump sends without region video in it
    /// (WIRE was recorded by running this same test on the merge's other parent). Video bytes are the
    /// system encoder's own business: of those only the rectangle, flags and a key frame's size count.
    #[cfg(target_os = "macos")]
    #[test]
    fn without_region_video_the_wire_is_as_before() {
        use super::*;
        const WIRE: &str = "
| first: video [0, 0, 1920, 1080] flags 1
| scrolled: video [0, 0, 1920, 1080] flags 0
| still: exact 17 161287d4d9c1ddfe
| caret: exact 2 567077dd736ea196
| window: video [0, 0, 1920, 1080] flags 0
| window: video [0, 0, 1920, 1080] flags 0
| window: video [0, 0, 1920, 1080] flags 0
| window: video [0, 0, 1920, 1080] flags 0
| window: video [0, 0, 1920, 1080] flags 0
| caret on video: exact 2 a1b2541186764984
| still: exact 17 055932d2a89df109
| window: video [0, 0, 1920, 1080] flags 0
| photo: video [0, 0, 1920, 1080] flags 0
| spot in the photo: exact 1 4c0bacac1f60df5a
| still: exact 17 51aa77608a1690d4
| asked: video [0, 0, 1920, 1080] flags 0
";
        let (w, h) = (1920, 1080);
        let mut v = Watcher::new(w, h, page(w, h, 0), move |out, rx, cap| {
            pump(&out, &rx, &AtomicBool::new(false), &cap, (w, h), &AtomicBool::new(false), true, &Default::default(), sound_waker(channel().0)).unwrap();
        });
        let mut wire = String::new();
        let mut note = |name: &str, got: Vec<Got>| {
            wire += &format!("| {name}:");
            // Runs of the same kind in one line: how many, where in all, and a digest of the bytes.
            let (mut n, mut sum) = (0, 0xcbf29ce484222325u64);
            let mut mix = |b: &[u8]| b.iter().for_each(|&b| sum = (sum ^ b as u64).wrapping_mul(0x100000001b3));
            for g in got {
                match g {
                    Got::Video { at, flags, picture } => {
                        // (Some encoders make every picture a key frame, with its size.)
                        assert!(picture == Some((1440, 810)) || picture.is_none() && !["first", "asked"].contains(&name), "{name}: {picture:?}");
                        wire += &format!(" video {at:?} flags {flags}");
                    }
                    Got::Exact { at, bytes } => {
                        n += 1;
                        at.iter().for_each(|v| mix(&(*v as u32).to_be_bytes()));
                        mix(&bytes);
                    }
                }
            }
            wire += &if n > 0 { format!(" exact {n} {sum:016x}\n") } else { "\n".into() };
        };
        let (still, scrolled) = (page(w, h, 0), page(w, h, 7));
        note("first", v.next(None, false));
        note("scrolled", v.next(Some(&scrolled), true));
        note("still", v.next(None, true));
        assert_eq!(v.off(&scrolled), (0, 0));
        // A caret on an exact picture; then a window's worth of motion, a caret right after it,
        // and the repaint.
        let caret = with_patch(&scrolled, w, [900, 500, 2, 20], 1);
        note("caret", v.next(Some(&caret), true));
        for i in 0..5 {
            note("window", v.next(Some(&with_patch(&scrolled, w, [256, 256, 384, 256], i)), true));
        }
        let moved = with_patch(&scrolled, w, [256, 256, 384, 256], 4);
        note("caret on video", v.next(Some(&with_patch(&moved, w, [900, 500, 2, 20], 1)), true));
        note("still", v.next(None, true));
        // Right after video, few tiles but too detailed to send losslessly, then a spot in them.
        note("window", v.next(Some(&with_patch(&still, w, [256, 256, 384, 256], 7)), true));
        let photo = with_patch(&with_patch(&still, w, [256, 256, 384, 256], 7), w, [1280, 640, 256, 128], 9);
        note("photo", v.next(Some(&photo), true));
        note("spot in the photo", v.next(Some(&with_patch(&photo, w, [1504, 732, 2, 16], 5)), true));
        note("still", v.next(None, true));
        assert!(v.shows(&with_patch(&photo, w, [1504, 732, 2, 16], 5)));
        note("asked", v.next(None, false));
        println!("\n{wire}");
        assert_eq!(wire.trim(), WIRE.trim());
    }

    /// Region video on: a moving window goes out as a box of its own size, the text around it
    /// never leaves the lossless state, and every change of stream starts one the viewer can
    /// decode (key frame, reset flags).
    #[cfg(target_os = "macos")]
    #[test]
    fn region_video_leaves_the_rest_of_the_screen_exact() {
        use super::*;
        let (w, h) = (1920, 1080);
        let still = page(w, h, 0);
        let mut v = Watcher::new(w, h, still.clone(), move |out, rx, cap| {
            pump_with(&out, &rx, &AtomicBool::new(false), &cap, (w, h), &AtomicBool::new(false), true, &Default::default(), sound_waker(channel().0), Some(Regional::new(false)), platform::video).unwrap();
        });
        let whole = |got: &[Got]| matches!(got, [Got::Video { at: [0, 0, 1920, 1080], flags: 1, picture: Some((1440, 810)) }]);
        // Repaints may come in several updates.
        let settle = |v: &mut Watcher, px: &[u32]| {
            for _ in 0..50 {
                if v.off(px) == (0, 0) {
                    return;
                }
                assert!(v.next(None, true).iter().all(|g| matches!(g, Got::Exact { .. })), "video of a still screen");
            }
            panic!("never exact: {:?} pixels off", v.off(px));
        };
        let got = v.next(None, false);
        assert!(whole(&got), "{got:?}");
        settle(&mut v, &still);
        let window = [256, 256, 384, 256];
        for round in 0..2 {
            let mut last = Vec::new();
            for i in 0..20 {
                // Every fifth picture also blinks a caret far from the window.
                last = with_patch(&still, w, window, i + round * 100);
                if i % 5 == 0 {
                    last = with_patch(&last, w, [1500, 900, 2, 20], i + 1);
                }
                let got = v.next(Some(&last), true);
                let videos: Vec<_> = got.iter().filter_map(|g| match g { Got::Video { at, flags, picture } => Some((*at, *flags, *picture)), _ => None }).collect();
                match videos[..] {
                    [(at, flags, picture)] => {
                        assert_eq!(at, window, "round {round}, picture {i}");
                        if i == 0 {
                            assert_eq!((flags, picture), (3, Some((384, 256))), "a new stream");
                        } else {
                            assert_eq!(flags, 0, "round {round}, picture {i}: the same stream");
                        }
                    }
                    _ => panic!("round {round}, picture {i}: {got:?}"),
                }
                assert_eq!(v.off(&last), (384 * 256, 0), "round {round}, picture {i}: only the window isn't exact");
            }
            settle(&mut v, &last);
            // The whole screen moves: whole-screen video, on a decoder of its own again.
            let scrolled = page(w, h, 7 + round as usize);
            let got = v.next(Some(&scrolled), true);
            assert!(whole(&got), "round {round}: {got:?}");
            settle(&mut v, &scrolled);
            // Back to the first page, exact, for the next round.
            v.next(Some(&still), true);
            settle(&mut v, &still);
        }
    }

    /// A window moves; right after it a photo appears (few tiles, too many bytes to send
    /// losslessly), then a spot in the photo changes. The final picture, and what's shown.
    #[cfg(target_os = "macos")]
    fn photo_after_motion(v: &mut Watcher) -> Vec<u32> {
        let (w, still) = (v.w, page(v.w, v.h, 0));
        v.next(None, false);
        while v.off(&still) != (0, 0) {
            v.next(None, true);
        }
        let moved = with_patch(&still, w, [256, 256, 384, 256], 7);
        v.next(Some(&moved), true);
        let photo = with_patch(&moved, w, [1280, 640, 256, 128], 9);
        assert!(v.next(Some(&photo), true).iter().any(|g| matches!(g, Got::Video { .. })));
        let last = with_patch(&photo, w, [1504, 732, 2, 16], 5);
        v.next(Some(&last), true);
        for _ in 0..50 {
            if v.off(&last) == (0, 0) {
                break;
            }
            v.next(None, true);
        }
        last
    }

    /// The size of a photo's tiles is measured before anything enters the viewer's zlib
    /// stream, so what follows still decodes.
    #[cfg(target_os = "macos")]
    #[test]
    fn region_video_keeps_the_lossless_stream_whole_after_a_photo() {
        use super::*;
        let (w, h) = (1920, 1080);
        let mut v = Watcher::new(w, h, page(w, h, 0), move |out, rx, cap| {
            pump_with(&out, &rx, &AtomicBool::new(false), &cap, (w, h), &AtomicBool::new(false), true, &Default::default(), sound_waker(channel().0), Some(Regional::new(false)), platform::video).unwrap();
        });
        let last = photo_after_motion(&mut v);
        assert_eq!(v.off(&last), (0, 0));
    }

    /// Watch a running share server as a viewer that takes scaled H.264 would, and report how
    /// long its picture was the lossless one (after a video picture, once ZRLE has covered
    /// the whole screen again). Opt-in, against any server you may sign in to:
    /// ITDA_PROBE_ADDR=127.0.0.1:5910 ITDA_PROBE_PASS=… [ITDA_PROBE_SECS=20] [ITDA_PROBE_VIEW=500]
    /// cargo test --release probe_share_server -- --ignored --nocapture
    #[cfg(target_os = "macos")]
    #[test]
    #[ignore]
    fn probe_share_server() {
        use super::*;
        let addr = std::env::var("ITDA_PROBE_ADDR").expect("ITDA_PROBE_ADDR");
        let pass = std::env::var("ITDA_PROBE_PASS").expect("ITDA_PROBE_PASS");
        let secs: u64 = std::env::var("ITDA_PROBE_SECS").ok().and_then(|s| s.parse().ok()).unwrap_or(20);
        let view: Option<i32> = std::env::var("ITDA_PROBE_VIEW").ok().and_then(|s| s.parse().ok());
        let mut c = TcpStream::connect(&addr).unwrap();
        c.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
        let mut b12 = [0; 12];
        c.read_exact(&mut b12).unwrap();
        c.write_all(b"RFB 003.008\n").unwrap();
        let mut n = [0; 1];
        c.read_exact(&mut n).unwrap();
        let mut types = vec![0; n[0] as usize];
        c.read_exact(&mut types).unwrap();
        assert!(types.contains(&2), "no VNC auth: {types:?}");
        c.write_all(&[2]).unwrap();
        let mut challenge = [0; 16];
        c.read_exact(&mut challenge).unwrap();
        c.write_all(&vnc_response(&challenge, &pass)).unwrap();
        let mut status = [0; 4];
        c.read_exact(&mut status).unwrap();
        if u32::from_be_bytes(status) != 0 {
            let mut why = Vec::new();
            let _ = c.read_to_end(&mut why);
            panic!("sign-in refused ({}): {}", u32::from_be_bytes(status), String::from_utf8_lossy(why.get(4..).unwrap_or_default()));
        }
        c.write_all(&[1]).unwrap();
        let mut init = [0; 24];
        c.read_exact(&mut init).unwrap();
        let (w, h) = (u16::from_be_bytes([init[0], init[1]]) as usize, u16::from_be_bytes([init[2], init[3]]) as usize);
        let mut name = vec![0; u32::from_be_bytes(init[20..24].try_into().unwrap()) as usize];
        c.read_exact(&mut name).unwrap();
        let bpp = init[4] as usize / 8;
        let encodings = |c: &mut TcpStream, with_view: bool| {
            let mut e = vec![ENC_H264, ENC_ITDA_SCALED_VIDEO, ENC_ZRLE, 0];
            if let (true, Some(v)) = (with_view, view) {
                e.push(crate::enc::ENC_ITDA_VIEW_SCALE + v);
            }
            let mut m = vec![2, 0];
            m.extend_from_slice(&(e.len() as u16).to_be_bytes());
            e.iter().for_each(|x| m.extend_from_slice(&x.to_be_bytes()));
            c.write_all(&m).unwrap();
        };
        let request = |c: &mut TcpStream, incremental: bool| {
            let mut m = vec![3, incremental as u8, 0, 0, 0, 0];
            m.extend_from_slice(&(w as u16).to_be_bytes());
            m.extend_from_slice(&(h as u16).to_be_bytes());
            c.write_all(&m).unwrap();
        };
        encodings(&mut c, false);
        request(&mut c, false);
        println!("probe: {w}x{h}, {} bits a pixel, view {view:?}", bpp * 8);
        let start = Instant::now();
        let (mut videos, mut video_bytes, mut zrle_rects, mut zrle_bytes) = (0usize, 0usize, 0usize, 0usize);
        let mut sizes: Vec<(usize, usize)> = Vec::new();
        // Time the viewer's picture was the lossless one, and since when it is (None: lossy).
        let (mut sharp_time, mut sharp_since, mut cover) = (Duration::ZERO, Some(start), 0usize);
        let mut second = (0u64, 0usize, 0usize);
        let mut told_view = false;
        while start.elapsed() < Duration::from_secs(secs) {
            let mut t = [0; 1];
            c.set_read_timeout(Some(Duration::from_millis(500))).unwrap();
            let got = c.read(&mut t);
            c.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
            match got {
                Ok(1) => {}
                Err(e) if matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut) => t[0] = 2,
                r => {
                    println!("  {:>6.2}s connection ended: {r:?}", start.elapsed().as_secs_f64());
                    break;
                }
            }
            match t[0] {
                0 => {
                    let mut hd = [0; 3];
                    c.read_exact(&mut hd).unwrap();
                    for _ in 0..u16::from_be_bytes([hd[1], hd[2]]) {
                        let mut r = [0; 12];
                        c.read_exact(&mut r).unwrap();
                        let at = |i: usize| u16::from_be_bytes([r[i], r[i + 1]]) as usize;
                        let (rw, rh) = (at(4), at(6));
                        let enc = i32::from_be_bytes(r[8..12].try_into().unwrap());
                        let mut len = [0; 4];
                        let data = match enc {
                            ENC_H264 | ENC_ZRLE => {
                                c.read_exact(&mut len).unwrap();
                                let n = u32::from_be_bytes(len) as usize + if enc == ENC_H264 { 4 } else { 0 };
                                let mut d = vec![0; n];
                                c.read_exact(&mut d).unwrap();
                                d
                            }
                            0 => {
                                let mut d = vec![0; rw * rh * bpp];
                                c.read_exact(&mut d).unwrap();
                                d
                            }
                            e => panic!("unexpected encoding {e}"),
                        };
                        if enc == ENC_H264 {
                            videos += 1;
                            video_bytes += data.len();
                            second.1 += 1;
                            if let Some(s) = crate::h264_mac::tests::sps_size(&data[4..]) {
                                if !sizes.contains(&s) {
                                    println!("  {:>6.2}s video picture {}x{}", start.elapsed().as_secs_f64(), s.0, s.1);
                                    sizes.push(s);
                                }
                            }
                            if let Some(s) = sharp_since.take() {
                                sharp_time += s.elapsed();
                            }
                            cover = 0;
                            if !told_view && view.is_some() {
                                told_view = true;
                                encodings(&mut c, true); // as noVNC does once it has seen video
                            }
                        } else {
                            zrle_rects += 1;
                            zrle_bytes += data.len();
                            second.2 += rw * rh;
                            cover += rw * rh;
                            if sharp_since.is_none() && cover >= w * h {
                                sharp_since = Some(Instant::now());
                            }
                        }
                    }
                    request(&mut c, true);
                }
                2 => {}
                3 => {
                    let mut hd = [0; 7];
                    c.read_exact(&mut hd).unwrap();
                    let n = i32::from_be_bytes(hd[3..7].try_into().unwrap()).unsigned_abs() as usize;
                    let mut d = vec![0; n];
                    c.read_exact(&mut d).unwrap();
                }
                m => panic!("unexpected message {m}"),
            }
            let s = start.elapsed().as_secs();
            if s != second.0 {
                println!("  {:>3}s: {} video, {} exact px, {}", second.0, second.1, second.2, if sharp_since.is_some() { "sharp" } else { "lossy" });
                second = (s, 0, 0);
            }
        }
        let total = start.elapsed();
        if let Some(s) = sharp_since {
            sharp_time += s.elapsed();
        }
        println!("probe {:.1}s: {videos} video frames ({} KB), {zrle_rects} ZRLE rects ({} KB); sharp {:.0}% of the time, {} at the end",
            total.as_secs_f64(), video_bytes / 1024, zrle_bytes / 1024, 100.0 * sharp_time.as_secs_f64() / total.as_secs_f64(), if sharp_since.is_some() { "sharp" } else { "lossy" });
    }

    #[test]
    fn video_bitrate_by_screen_size() {
        use super::video_bitrate;
        assert_eq!(video_bitrate(3840, 2160), 16_000_000);
        assert_eq!(video_bitrate(1920, 1080), 4_147_200);
        assert_eq!(video_bitrate(1280, 720), 3_000_000);
    }

    /// The Mac's real sound through the production pump: confirmation in an update, then
    /// begin and S16 data once the viewer enables it. Opt-in (plays a quiet system sound;
    /// skipped unless Screen Recording is already allowed).
    /// cargo test --release pump_sends_mac_sound -- --ignored --nocapture
    #[cfg(target_os = "macos")]
    #[test]
    #[ignore]
    fn pump_sends_mac_sound() {
        use super::*;
        if !platform::audio_supported() {
            return println!("skipped: needs macOS 13+ and Screen Recording already allowed");
        }
        let cap = Mutex::new(platform::fixed_capture(64, 64, vec![0x404040; 64 * 64]));
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let mut c = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        c.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let (socket, _) = listener.accept().unwrap();
        let (tx, rx) = channel();
        let sound = sound_waker(tx.clone());
        let worker = std::thread::spawn(move || {
            let out = Outbox::new(socket).unwrap();
            pump(&out, &rx, &AtomicBool::new(false), &cap, (64, 64), &AtomicBool::new(false), true, &Default::default(), sound).unwrap();
        });
        tx.send(Msg::Encodings(vec![ENC_ZRLE, crate::audio::ENC_QEMU_AUDIO])).unwrap();
        tx.send(Msg::Request { incremental: false }).unwrap();
        let u32_of = |c: &mut TcpStream| u32::from_be_bytes(rd::<4>(c).unwrap());
        // (type, op, bytes): the server messages that arrive.
        let next = |c: &mut TcpStream| -> (u8, u16, usize) {
            match rd::<1>(c).unwrap()[0] {
                0 => {
                    let n = u16::from_be_bytes(rd::<3>(c).unwrap()[1..].try_into().unwrap());
                    let mut audio = 0;
                    for _ in 0..n {
                        let r = rd::<12>(c).unwrap();
                        match i32::from_be_bytes(r[8..].try_into().unwrap()) {
                            crate::audio::ENC_QEMU_AUDIO => audio += 1,
                            ENC_ZRLE => {
                                let n = u32_of(c) as usize;
                                crate::rfb::rd_vec(c, n).unwrap();
                            }
                            e => panic!("encoding {e}"),
                        }
                    }
                    (0, audio, 0)
                }
                255 => {
                    let h = rd::<3>(c).unwrap();
                    let op = u16::from_be_bytes([h[1], h[2]]);
                    let len = if op == 2 { u32_of(c) as usize } else { 0 };
                    crate::rfb::rd_vec(c, len).unwrap();
                    (255, op, len)
                }
                t => panic!("message {t}"),
            }
        };
        assert_eq!(next(&mut c), (0, 1, 0), "the first update confirms audio");
        tx.send(Msg::Audio(crate::audio::Op::Format(crate::audio::Format::DEFAULT))).unwrap();
        tx.send(Msg::Audio(crate::audio::Op::Enable)).unwrap();
        std::thread::sleep(Duration::from_secs(2)); // (the capture starting)
        let _ = std::process::Command::new("/usr/bin/afplay").args(["-v", "0.15", "/System/Library/Sounds/Tink.aiff"]).status();
        let mut got = Vec::new();
        while got.last() != Some(&(255, 0, 0)) {
            got.push(next(&mut c));
        }
        let bytes: usize = got.iter().filter(|m| m.1 == 2).map(|m| m.2).sum();
        println!("{} messages, {bytes} bytes of S16 stereo ({} ms)", got.len(), bytes / 4 / 48);
        assert_eq!(got[0], (255, 1, 0), "begin first");
        assert!(bytes > 4000 && got.iter().all(|m| m.0 == 255 && (m.1 != 2 || m.2 % 4 == 0)));
        tx.send(Msg::Gone).unwrap();
        worker.join().unwrap();
    }

    #[test]
    fn dropped_frames_are_skipped_only_briefly() {
        use super::{Drops, MAX_SKIP};
        use std::time::{Duration, Instant};
        let t0 = Instant::now();
        let at = |ms: u64| t0 + Duration::from_millis(ms);
        let mut d = Drops::default();
        // A few drops, then a picture: all skipped, and the next drops start afresh.
        assert!(d.skip(at(0)) && d.skip(at(16)) && d.skip(at(32)));
        d.clear();
        assert!(d.skip(at(200)));
        // Empty answers that go on (the last picture before the screen stops, a failing
        // encoder): past MAX_SKIP the picture is sent losslessly.
        let mut t = 200;
        while d.skip(at(t)) {
            t += 16;
            assert!(Duration::from_millis(t - 200) <= MAX_SKIP + Duration::from_millis(16), "skipped for {t} ms");
        }
        assert!(Duration::from_millis(t - 200) >= MAX_SKIP);
        // Then a following drop may be skipped again.
        assert!(d.skip(at(t + 16)));
    }

    #[test]
    fn video_waits_for_the_frame_gap_or_the_fallback_poll() {
        use super::{video_wait, VIDEO_FRAME, VIDEO_POLL};
        use std::time::Duration;
        let ms = Duration::from_millis;
        // A frame arrived: go as soon as the gap allows.
        assert_eq!(video_wait(VIDEO_FRAME, ms(4), true), VIDEO_FRAME - ms(4));
        assert_eq!(video_wait(VIDEO_FRAME, VIDEO_FRAME + ms(5), true), Duration::ZERO);
        // None arrived (or the one named was already taken): don't spin, poll as a fallback.
        assert_eq!(video_wait(VIDEO_FRAME, VIDEO_FRAME + ms(5), false), VIDEO_POLL);
    }

    #[test]
    fn a_failed_video_encoder_is_tried_again() {
        use super::{VideoRetry, VIDEO_RETRY, VIDEO_RETRY_MOST};
        use std::time::{Duration, Instant};
        let (mut now, mut r) = (Instant::now(), VideoRetry::default());
        assert!(r.ready(now));
        r.failed(now);
        assert!(!r.ready(now) && r.ready(now + VIDEO_RETRY));
        // Failing at every try: in an hour, few of them.
        let end = now + Duration::from_secs(3600);
        let mut tries = 0;
        while now < end {
            now += Duration::from_secs(1);
            if r.ready(now) {
                r.failed(now);
                tries += 1;
            }
        }
        assert!((12..25).contains(&tries), "{tries}");
        // Fine for long after the last one: a failure then is again tried soon.
        now += VIDEO_RETRY_MOST * 3;
        r.failed(now);
        assert!(r.ready(now + VIDEO_RETRY));
    }

    /// A real encoder that fails at its third picture, the first time one is made; the next one
    /// is only made at the second try. `box_only`: nothing happens to the whole screen's.
    #[cfg(any(windows, target_os = "macos"))]
    mod failing {
        use super::super::{platform, Video, VideoEncode};
        use std::cell::Cell;
        thread_local!(static MADE: Cell<u32> = const { Cell::new(0) });

        struct Failing(Video, u32);
        impl VideoEncode for Failing {
            fn size(&self) -> (usize, usize) { self.0.size() }
            fn source(&self) -> (usize, usize) { self.0.source() }
            fn encode(&mut self, px: &[u32], stride: usize, key: bool) -> std::io::Result<Vec<u8>> {
                self.1 += 1;
                if self.1 >= 3 { Err(std::io::Error::other("the driver restarted")) } else { self.0.encode(px, stride, key) }
            }
            fn bitrate(&self) -> u32 { self.0.bitrate() }
            fn set_bitrate(&mut self, bps: u32) { self.0.set_bitrate(bps) }
        }

        pub fn any(w: usize, h: usize, vw: usize, vh: usize) -> Option<Video> {
            let v = platform::video(w, h, vw, vh)?;
            match MADE.replace(MADE.get() + 1) {
                0 => Some(Box::new(Failing(v, 0))),
                1 => None,
                _ => Some(v),
            }
        }

        #[cfg(target_os = "macos")]
        pub fn box_only(w: usize, h: usize, vw: usize, vh: usize) -> Option<Video> {
            if w == 1920 { platform::video(w, h, vw, vh) } else { any(w, h, vw, vh) }
        }
    }

    /// The pump itself: video, the encoder fails, lossless pictures, and video again (a new
    /// stream) once a try succeeds.
    #[cfg(any(windows, target_os = "macos"))]
    #[test]
    fn video_comes_back_after_the_encoder_failed() {
        use super::*;
        let (w, h) = (640, 360);
        if platform::video(w, h, w, h).is_none() {
            return eprintln!("skipped: no H.264 encoder here");
        }
        let mut v = Watcher::new(w, h, page(w, h, 0), move |out, rx, cap| {
            pump_with(&out, &rx, &AtomicBool::new(false), &cap, (w, h), &AtomicBool::new(false), true, &Default::default(), sound_waker(channel().0), None, failing::any).unwrap();
        });
        assert!(v.video(None, false));
        let (mut failed, mut scroll) = (None, 0);
        let start = Instant::now();
        loop {
            assert!(start.elapsed() < VIDEO_RETRY * 10, "no video any more");
            scroll += 1;
            let px = page(w, h, scroll % 20);
            let asked = Instant::now(); // (the encoder fails after this)
            let got = v.next(Some(&px), true);
            let flags = got.iter().find_map(|g| match g { Got::Video { flags, .. } => Some(*flags), _ => None });
            match (failed, flags) {
                (None, Some(_)) => {}
                (None, None) => {
                    // (Everything: what video painted before isn't exact.)
                    assert!(v.shows(&px), "not all repainted after the failure");
                    failed = Some(asked);
                }
                (Some(_), None) => assert!(v.shows(&px)),
                (Some(at), Some(flags)) => {
                    // The first try fails too: the second comes twice as long after it.
                    assert!(at.elapsed() >= VIDEO_RETRY * 3, "back after {:?}", at.elapsed());
                    assert_eq!(flags & crate::enc::H264_RESET, crate::enc::H264_RESET, "a stream the viewer can start with");
                    return;
                }
            }
            std::thread::sleep(Duration::from_millis(30));
        }
    }

    /// Region video whose box can't be encoded: whole-screen video meanwhile, then boxes again.
    #[cfg(target_os = "macos")]
    #[test]
    fn region_video_comes_back_after_its_encoder_failed() {
        use super::*;
        let (w, h) = (1920, 1080);
        let still = page(w, h, 0);
        let mut v = Watcher::new(w, h, still.clone(), move |out, rx, cap| {
            pump_with(&out, &rx, &AtomicBool::new(false), &cap, (w, h), &AtomicBool::new(false), true, &Default::default(), sound_waker(channel().0), Some(Regional::new(false)), failing::box_only).unwrap();
        });
        v.next(None, false);
        while !v.shows(&still) {
            v.next(None, true);
        }
        // What went out, in turn: a box, the whole screen, a box.
        let (mut turns, start, mut i) = (Vec::new(), Instant::now(), 0);
        while turns != [true, false, true] {
            assert!(start.elapsed() < VIDEO_RETRY * 10, "{turns:?}");
            i += 1;
            for g in v.next(Some(&with_patch(&still, w, [256, 256, 384, 256], i)), true) {
                let Got::Video { at, .. } = g else { continue };
                if turns.last() != Some(&(at[2] != w)) {
                    turns.push(at[2] != w);
                }
            }
            std::thread::sleep(Duration::from_millis(30));
        }
    }

    #[test]
    fn pointer_is_the_viewers_where_it_left_it_or_just_after() {
        use super::steering;
        use std::time::{Duration, Instant};
        let now = Instant::now();
        let long_ago = now - Duration::from_secs(5);
        assert!(!steering(None, 10, 10, now), "a viewer that never moved it");
        assert!(steering(Some((10, 10, long_ago)), 11, 9, now), "still where the viewer put it");
        assert!(!steering(Some((10, 10, long_ago)), 40, 10, now), "moved by someone else");
        assert!(steering(Some((10, 10, now)), 40, 10, now), "the viewer's move not applied yet");
    }

    #[test]
    fn pointer_motion_rectangle_carries_itdas_mark() {
        let mut out = Vec::new();
        super::pointer_motion(&mut out, true);
        super::pointer_motion(&mut out, false);
        assert_eq!(out, [0, 0, 0x49, 0x54, 0, 0, 0, 0, 0xff, 0xff, 0xfe, 0xff, 0, 1, 0x49, 0x54, 0, 0, 0, 0, 0xff, 0xff, 0xfe, 0xff]);
    }

    /// `ITDA_SOAK_ADDR=127.0.0.1:port ITDA_SOAK_PASS_FILE=… ITDA_SOAK_SECS=60`: watch a running
    /// high-performance share as a view-only viewer would (H.264, the pointer's shape and
    /// motion, a request every 16 ms; nothing is ever typed or clicked), to measure that
    /// server's memory from outside while it serves.
    #[test]
    #[ignore]
    fn hp_soak_viewer() {
        use super::*;
        use std::io::Write;
        let Ok(addr) = std::env::var("ITDA_SOAK_ADDR") else { return println!("skipped: no ITDA_SOAK_ADDR") };
        let pass = std::fs::read_to_string(std::env::var("ITDA_SOAK_PASS_FILE").unwrap()).unwrap().trim().to_string();
        let secs: u64 = std::env::var("ITDA_SOAK_SECS").ok().and_then(|s| s.parse().ok()).unwrap_or(60);
        let raw = crate::rfb::open(&addr, &crate::rfb::Creds { user: String::new(), pass }).expect("signed in");
        let crate::rfb::Raw { mut reader, mut writer, width, height, .. } = raw;
        let got = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let got2 = got.clone();
        std::thread::spawn(move || {
            let mut b = vec![0u8; 1 << 16];
            while let Ok(n) = reader.read(&mut b) {
                if n == 0 { break; }
                got2.fetch_add(n, Relaxed);
            }
        });
        // ITDA_SOAK_ENCODINGS: scaled (the default), what Itda's browser and Windows viewers ask
        // for: H.264 at the size the bitrate fills (a 4K screen goes out at 2/3, scaled by the
        // encoder); h264, a viewer that can't scale (the screen's size); zrle, one without
        // H.264 (Windows viewers where Media Foundation is missing).
        let scaled = vec![ENC_H264, ENC_ITDA_SCALED_VIDEO, ENC_ZRLE, ENC_VMWARE_CURSOR, ENC_CURSOR, ENC_POINTER_MOTION];
        let encs: Vec<i32> = match std::env::var("ITDA_SOAK_ENCODINGS").as_deref() {
            Ok("zrle") => vec![ENC_ZRLE, 1, 0, ENC_CURSOR, ENC_EXT_DESKTOP_SIZE, -223, crate::rfb::ENC_EXT_CLIPBOARD],
            Ok("h264") => scaled.into_iter().filter(|&e| e != ENC_ITDA_SCALED_VIDEO).collect(),
            Ok("scaled") | Err(_) => scaled,
            Ok(other) => panic!("ITDA_SOAK_ENCODINGS={other}: scaled, h264 or zrle"),
        };
        let mut m = vec![2u8, 0, 0, encs.len() as u8];
        for e in encs {
            m.extend_from_slice(&e.to_be_bytes());
        }
        writer.write_all(&m).unwrap();
        let req = |inc: u8| [&[3u8, inc, 0, 0, 0, 0][..], &width.to_be_bytes(), &height.to_be_bytes()].concat();
        writer.write_all(&req(0)).unwrap();
        let until = Instant::now() + Duration::from_secs(secs);
        while Instant::now() < until {
            if writer.write_all(&req(1)).is_err() { break; }
            std::thread::sleep(Duration::from_millis(16));
        }
        println!("soak: {secs} s, {} MB received", got.load(Relaxed) >> 20);
    }

    /// A viewer's pump on the real screen for 20 s: the process's footprint stays flat (it
    /// grew by about 120 KB a turn while AppKit's autoreleased objects piled up in the pump
    /// thread, which has no run loop to drain them).
    #[cfg(target_os = "macos")]
    #[test]
    #[ignore]
    fn hp_pump_real_screen_memory_stays_flat() {
        use super::*;
        if !objc2_core_graphics::CGPreflightScreenCaptureAccess() {
            return println!("skipped: Screen Recording not allowed");
        }
        unsafe extern "C" {
            fn proc_pid_rusage(pid: i32, flavor: i32, buffer: *mut [u64; 64]) -> i32;
        }
        let footprint = || {
            let mut b = [0u64; 64];
            assert_eq!(unsafe { proc_pid_rusage(std::process::id() as i32, 2, &mut b) }, 0);
            b[9] >> 20 // rusage_info_v2.ri_phys_footprint (after the 16-byte uuid), in MB
        };
        let cap = platform::capture().expect("capture");
        let (w, h) = { let c = cap.lock().unwrap(); (c.w, c.h) };
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let mut c = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (socket, _) = listener.accept().unwrap();
        let (tx, rx) = channel();
        let done = Arc::new(AtomicBool::new(false));
        let stop = done.clone();
        let worker = std::thread::spawn(move || {
            let out = Outbox::new(socket).unwrap();
            let _ = pump(&out, &rx, &AtomicBool::new(false), &cap, (w, h), &stop, false, &Default::default(), sound_waker(channel().0));
        });
        std::thread::spawn(move || std::io::copy(&mut c, &mut std::io::sink()));
        tx.send(Msg::Encodings(vec![ENC_ZRLE, ENC_VMWARE_CURSOR, ENC_CURSOR, ENC_POINTER_MOTION])).unwrap();
        tx.send(Msg::Request { incremental: false }).unwrap();
        let ask = |secs: u64| {
            let until = Instant::now() + Duration::from_secs(secs);
            while Instant::now() < until {
                let _ = tx.send(Msg::Request { incremental: true });
                std::thread::sleep(Duration::from_millis(16));
            }
        };
        ask(3);
        let before = footprint();
        ask(20);
        let after = footprint();
        done.store(true, Relaxed);
        let _ = tx.send(Msg::Gone);
        worker.join().unwrap();
        println!("footprint {before} MB -> {after} MB over 20 s");
        assert!(after < before + 100, "the pump's footprint grew from {before} MB to {after} MB");
    }

    /// The Mac high-performance pump on the real screen (needs Screen Recording already allowed
    /// for this terminal; never prompts, never moves the pointer): a viewer that draws the
    /// pointer gets its shape and Itda's relative-pointer announcement in the first update; a
    /// view-only viewer gets neither. `cargo test hp_pump_real -- --ignored --nocapture`
    #[cfg(target_os = "macos")]
    #[test]
    #[ignore]
    fn hp_pump_real_screen_cursor_and_motion() {
        use super::*;
        if !objc2_core_graphics::CGPreflightScreenCaptureAccess() {
            return println!("skipped: Screen Recording not allowed");
        }
        let cap = platform::capture().expect("capture");
        let (w, h) = { let c = cap.lock().unwrap(); (c.w, c.h) };
        // (cursor rect (w, h, hotspot), motion rect (x, y), picture rects) of the first update.
        let first = |view_only: bool| {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let mut c = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
            c.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            let (socket, _) = listener.accept().unwrap();
            let (tx, rx) = channel();
            let cap = cap.clone();
            let worker = std::thread::spawn(move || {
                let out = Outbox::new(socket).unwrap();
                let _ = pump(&out, &rx, &AtomicBool::new(false), &cap, (w, h), &AtomicBool::new(false), view_only, &Default::default(), sound_waker(channel().0));
            });
            tx.send(Msg::Encodings(vec![ENC_ZRLE, ENC_VMWARE_CURSOR, ENC_CURSOR, ENC_POINTER_MOTION])).unwrap();
            tx.send(Msg::Request { incremental: false }).unwrap();
            assert_eq!(rd::<1>(&mut c).unwrap()[0], 0, "a FramebufferUpdate");
            let n = u16::from_be_bytes(rd::<3>(&mut c).unwrap()[1..].try_into().unwrap());
            let (mut cursor, mut motion, mut picture) = (None, None, 0);
            for _ in 0..n {
                let r = rd::<12>(&mut c).unwrap();
                let at = |i: usize| u16::from_be_bytes([r[i], r[i + 1]]);
                match i32::from_be_bytes(r[8..].try_into().unwrap()) {
                    ENC_VMWARE_CURSOR => {
                        let kind = rd::<2>(&mut c).unwrap()[0];
                        assert_eq!(kind, 1, "alpha cursor");
                        let px = crate::rfb::rd_vec(&mut c, at(4) as usize * at(6) as usize * 4).unwrap();
                        assert!(px.chunks(4).any(|p| p[3] > 0x80), "visible pixels");
                        cursor = Some((at(4), at(6), at(0), at(2)));
                    }
                    ENC_POINTER_MOTION => motion = Some((at(0), at(2))),
                    ENC_ZRLE => {
                        let len = u32::from_be_bytes(rd::<4>(&mut c).unwrap()) as usize;
                        crate::rfb::rd_vec(&mut c, len).unwrap();
                        picture += 1;
                    }
                    e => panic!("encoding {e}"),
                }
            }
            tx.send(Msg::Gone).unwrap();
            worker.join().unwrap();
            (cursor, motion, picture)
        };
        let (cursor, motion, picture) = first(false);
        println!("{w}x{h}: cursor {cursor:?}, motion {motion:?}, {picture} ZRLE rects");
        assert!(cursor.is_some_and(|(cw, ch, ..)| cw >= 8 && ch >= 8), "the pointer's shape");
        assert_eq!(motion, Some((1, ITDA_MARK)), "relative pointer announced, pointer shown");
        assert!(picture > 0);
        let (cursor, motion, picture) = first(true);
        assert_eq!((cursor, motion), (None, None), "view-only: pointer drawn in, nothing announced");
        assert!(picture > 0);
    }

    #[test]
    fn nearby_devices_are_this_network_or_tailnet() {
        let near = |s: &str| super::near(s.parse().unwrap());
        for ip in ["192.168.0.54", "10.0.0.7", "172.20.1.2", "127.0.0.1", "169.254.3.4", "100.101.10.3", "fe80::1c2d:3e4f:5a6b:7c8d", "fd7a:115c:a1e0::1", "::ffff:192.168.0.9"] {
            assert!(near(ip), "{ip}");
        }
        for ip in ["8.8.8.8", "100.128.0.1", "211.234.10.1", "2001:db8::1", "::ffff:1.2.3.4"] {
            assert!(!near(ip), "{ip}");
        }
    }
}
