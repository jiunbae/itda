//! RFB handshake: version, security (None / VNC / Apple ARD), init.

use std::io::{self, BufReader, Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

/// 32bpp, depth 24, little-endian, R<<16 G<<8 B — identical to a Windows BGRX DIB,
/// and lets ZRLE use 3-byte CPIXELs.
pub const PIXEL_FORMAT: [u8; 16] = [32, 24, 0, 1, 0, 255, 0, 255, 0, 255, 16, 8, 0, 0, 0, 0];

pub const ENC_RAW: i32 = 0;
pub const ENC_COPYRECT: i32 = 1;
pub const ENC_ZRLE: i32 = 16;
pub const ENC_H264: i32 = crate::enc::ENC_H264;
pub const ENC_CURSOR: i32 = -239;
pub const ENC_DESKTOP_SIZE: i32 = -223;
pub const ENC_EXT_DESKTOP_SIZE: i32 = -308;
/// Extended Clipboard pseudo-encoding (handled in clip.rs).
pub const ENC_EXT_CLIPBOARD: i32 = 0xc0a1_e5ce_u32 as i32;
/// 'ITDS': this viewer scales an H.264 picture smaller than its rectangle (same aspect, even
/// size) up to fill it, so the server may encode fewer pixels than it shows. Every size change
/// comes as H264_RESET with an IDR.
pub use crate::enc::{ENC_ITDA_SCALED_VIDEO, ENC_ITDA_WIN_KEY};

/// Total bytes received from the server (for the stats display).
pub static RX_BYTES: AtomicU64 = AtomicU64::new(0);
/// The last server we logged in to is a Mac's Screen Sharing ("RFB 003.889", Apple auth).
/// It scrolls about one line per wheel click, where other servers scroll a Windows notch.
pub static APPLE: AtomicBool = AtomicBool::new(false);

/// Socket reader that counts received bytes.
pub struct Rx(pub TcpStream);

impl Read for Rx {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.0.read(buf)?;
        RX_BYTES.fetch_add(n as u64, Relaxed);
        Ok(n)
    }
}

pub struct Session {
    pub reader: BufReader<Rx>,
    pub writer: TcpStream,
    pub width: u16,
    pub height: u16,
    pub name: String,
}

/// Empty user = not given (prefer VNC password auth).
#[derive(Clone)]
pub struct Creds {
    pub user: String,
    pub pass: String,
}

// ---------------------------------------------------------------- extended clipboard
// Classic CutText is Latin-1 (noVNC turns anything else into '?', and reads our bytes as
// Latin-1): with the viewer's Extended Clipboard, text goes as UTF-8 both ways.

pub const CLIP_TEXT: u32 = 1;
pub const CLIP_CAPS: u32 = 1 << 24;
pub const CLIP_REQUEST: u32 = 1 << 25;
pub const CLIP_PEEK: u32 = 1 << 26;
pub const CLIP_NOTIFY: u32 = 1 << 27;
pub const CLIP_PROVIDE: u32 = 1 << 28;
pub const CLIP_MAX: u32 = 16 << 20;

/// ServerCutText carrying an extended clipboard message.
pub fn clip_msg(flags: u32, data: &[u8]) -> Vec<u8> {
    let mut m = vec![3, 0, 0, 0];
    m.extend_from_slice(&(-(4 + data.len() as i32)).to_be_bytes());
    m.extend_from_slice(&flags.to_be_bytes());
    m.extend_from_slice(data);
    m
}

pub fn clip_provide(text: &str) -> Vec<u8> {
    use flate2::{write::ZlibEncoder, Compression};
    let t = text.replace("\r\n", "\n");
    let mut inner = ((t.len() + 1) as u32).to_be_bytes().to_vec();
    inner.extend_from_slice(t.as_bytes());
    inner.push(0);
    let mut z = ZlibEncoder::new(Vec::new(), Compression::fast());
    let _ = z.write_all(&inner);
    clip_msg(CLIP_PROVIDE | CLIP_TEXT, &z.finish().unwrap_or_default())
}

/// The text in the viewer's Provide (zlib: length, UTF-8 text with a trailing NUL).
pub fn clip_text(data: &[u8]) -> Option<String> {
    // noVNC ends its stream with a full flush, not a finished zlib stream: read what decodes
    // (bounded: a small compressed message must not expand without end), then require all of
    // the declared text.
    let mut inner = Vec::new();
    let _ = flate2::read::ZlibDecoder::new(data).take(CLIP_MAX as u64 + 4).read_to_end(&mut inner);
    let n = u32::from_be_bytes(inner.get(..4)?.try_into().ok()?) as usize;
    let body = inner.get(4..4 + n)?;
    let body = body.strip_suffix(&[0]).unwrap_or(body);
    Some(String::from_utf8_lossy(body).replace("\r\n", "\n"))
}

/// Classic ServerCutText: Latin-1, anything else as '?' (for viewers without the Extended
/// Clipboard).
pub fn cut_text_latin1(text: &str) -> Vec<u8> {
    let t: Vec<u8> = text.replace("\r\n", "\n").chars().map(|c| u8::try_from(u32::from(c)).unwrap_or(b'?')).collect();
    let mut m = vec![3, 0, 0, 0];
    m.extend_from_slice(&(t.len() as u32).to_be_bytes());
    m.extend_from_slice(&t);
    m
}

/// "host" -> "host:5900", keeps explicit ports and bracketed IPv6.
pub fn addr(host: &str) -> String {
    match host.matches(':').count() {
        0 => format!("{host}:5900"),
        1 => host.to_string(),
        _ if host.starts_with('[') && host.contains("]:") => host.to_string(),
        _ => format!("[{host}]:5900"),
    }
}

/// An error whose `classify` category doesn't depend on its (translated) text.
#[derive(Debug)]
struct Kinded(&'static str, String);

impl std::fmt::Display for Kinded {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.write_str(&self.1)
    }
}

impl std::error::Error for Kinded {}

/// `io::Error` of `kind` that `classify` reports as `class` ("ssh_auth", "dns", ...).
pub fn kinded(kind: io::ErrorKind, class: &'static str, msg: impl Into<String>) -> io::Error {
    io::Error::new(kind, Kinded(class, msg.into()))
}

/// Itda's RFB 3.8 SecurityResult for Screen Recording refusal. Older Itda and noVNC
/// clients already read a reason for every nonzero result, so they see only the message.
pub(crate) const SCREEN_RECORDING_DENIED: u32 = 0x4954_4401;
const LEGACY_SCREEN_RECORDING_SUFFIX: &str = "\nitda:screen-recording-denied";

/// The server turned down the password itself (not a reason it gave, like a locked screen).
pub fn auth_failed(e: &io::Error) -> bool {
    e.get_ref().and_then(|i| i.downcast_ref::<Kinded>()).is_some_and(|k| k.0 == "auth")
}

pub fn err<T>(msg: impl Into<String>) -> io::Result<T> {
    Err(io::Error::new(io::ErrorKind::Other, msg.into()))
}

/// Errors that retrying won't fix (bad credentials): reconnect stops on these.
pub fn denied(msg: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::PermissionDenied, msg.into())
}

pub fn rd_u8(r: &mut impl Read) -> io::Result<u8> {
    let mut b = [0; 1];
    r.read_exact(&mut b)?;
    Ok(b[0])
}
pub fn rd_u16(r: &mut impl Read) -> io::Result<u16> {
    let mut b = [0; 2];
    r.read_exact(&mut b)?;
    Ok(u16::from_be_bytes(b))
}
pub fn rd_u32(r: &mut impl Read) -> io::Result<u32> {
    let mut b = [0; 4];
    r.read_exact(&mut b)?;
    Ok(u32::from_be_bytes(b))
}
pub fn rd_vec(r: &mut impl Read, n: usize) -> io::Result<Vec<u8>> {
    let mut v = vec![0; n];
    r.read_exact(&mut v)?;
    Ok(v)
}
fn rd_reason(r: &mut impl Read) -> io::Result<String> {
    let n = rd_u32(r)? as usize;
    Ok(String::from_utf8_lossy(&rd_vec(r, n.min(1 << 16))?).into_owned())
}

/// Connection progress callback ("resolve", "tcp", "auth", "init"), set by the session process.
pub static PROGRESS: OnceLock<fn(&str)> = OnceLock::new();

fn progress(stage: &str) {
    if let Some(f) = PROGRESS.get() {
        f(stage);
    }
}

pub fn connect(addr: &str, creds: &Creds) -> io::Result<Session> {
    crate::log!("connect {addr}");
    let r = handshake(addr, creds);
    if let Err(e) = &r {
        crate::log!("handshake failed: {e} [{}]", classify(e));
    }
    r
}

/// Coarse error category, for user-facing explanations.
pub fn classify(e: &io::Error) -> &'static str {
    use io::ErrorKind::*;
    if let Some(k) = e.get_ref().and_then(|i| i.downcast_ref::<Kinded>()) {
        return k.0;
    }
    // "declined": the reason a remote Itda sends (server.rs), in English on the wire.
    let msg = e.to_string();
    match (e.kind(), e.raw_os_error()) {
        _ if msg.contains("declined") => "declined",
        (PermissionDenied, _) => "auth",
        (_, Some(11001 | 11002 | 11004)) => "dns",
        (ConnectionRefused, _) => "refused",
        (TimedOut | WouldBlock, _) => "timeout",
        (_, Some(10051 | 10065)) => "unreachable",
        (ConnectionReset | ConnectionAborted | UnexpectedEof, _) => "reset",
        _ => "other",
    }
}

fn security_refusal(status: u32, reason: &str) -> io::Error {
    let reason = reason.trim();
    let legacy = reason.strip_suffix(LEGACY_SCREEN_RECORDING_SUFFIX);
    if status == SCREEN_RECORDING_DENIED || legacy.is_some() {
        return kinded(io::ErrorKind::PermissionDenied, "hp_screen_denied", legacy.unwrap_or(reason));
    }
    // A server that took the password but can't serve now can send a reason (e.g. screen locked).
    let lower = reason.to_ascii_lowercase();
    if !reason.is_empty() && !lower.contains("authentic") && !lower.contains("password") {
        return denied(reason);
    }
    kinded(io::ErrorKind::PermissionDenied, "auth", tr!("rfb.authFailed", reason = reason))
}

fn refused_by_service(reason: String) -> io::Error {
    let class = if reason.contains("declined") { "declined" } else { "rfb_refused" };
    kinded(io::ErrorKind::Other, class, tr!("rfb.refused", reason = reason))
}

/// How long a server may say nothing while signing in.
const QUIET: Duration = Duration::from_secs(20);
/// How long the answer to a password may take: the person at a shared PC may be asked first,
/// and has `server::ASK_TIME` to answer.
const ANSWER: Duration = Duration::from_secs(crate::server::ASK_TIME.as_secs() + 15);

fn authenticate(addr: &str, creds: &Creds, greeting: Duration) -> io::Result<Raw> {
    progress("resolve");
    let mut addrs: Vec<_> = addr.to_socket_addrs()?.collect();
    if addrs.is_empty() {
        return Err(kinded(io::ErrorKind::Other, "dns", tr!("conn.hostNotFound")));
    }
    // .local names often resolve to both IPv6 link-local and IPv4: try each, IPv4 first
    // (a Windows PC's link-local IPv6 is usually firewalled and only times out).
    addrs.sort_by_key(|a| a.is_ipv6());
    progress("tcp");
    let per_try = Duration::from_secs(if addrs.len() > 1 { 5 } else { 10 });
    let mut last = None;
    let mut sock = None;
    for sa in &addrs {
        match TcpStream::connect_timeout(sa, per_try) {
            Ok(s) => {
                sock = Some(s);
                break;
            }
            Err(e) => {
                crate::log!("tcp {sa}: {e}");
                last = Some(e);
            }
        }
    }
    let Some(s) = sock else { return Err(last.unwrap()) };
    s.set_nodelay(true)?;
    crate::keepalive::watch(&s, crate::keepalive::DEVICE);
    // A server that accepts but never speaks shouldn't hang the connect forever.
    s.set_read_timeout(Some(greeting))?;
    let mut w = s.try_clone()?;
    let mut r = BufReader::with_capacity(1 << 20, Rx(s));

    // ProtocolVersion. macOS announces 3.889; we speak 3.8.
    let mut v = [0u8; 12];
    r.read_exact(&mut v)?;
    r.get_ref().0.set_read_timeout(Some(QUIET))?;
    if &v[..4] != b"RFB " {
        return Err(kinded(io::ErrorKind::Other, "not_vnc", tr!("rfb.notVnc")));
    }
    let minor: u32 = std::str::from_utf8(&v[8..11]).ok().and_then(|s| s.parse().ok()).unwrap_or(3);
    let minor = match minor {
        8.. => 8,
        7 => 7,
        _ => 3,
    };
    crate::log!("server version {:?} -> 3.{minor}", String::from_utf8_lossy(&v).trim_end());
    let mut apple = &v[..11] == b"RFB 003.889";
    w.write_all(format!("RFB 003.00{minor}\n").as_bytes())?;

    let sec = if minor == 3 {
        match rd_u32(&mut r)? {
            0 => return Err(refused_by_service(rd_reason(&mut r)?)),
            t => t as u8,
        }
    } else {
        let n = rd_u8(&mut r)? as usize;
        if n == 0 {
            return Err(refused_by_service(rd_reason(&mut r)?));
        }
        let types = rd_vec(&mut r, n)?;
        let has = |t| types.contains(&t);
        apple |= has(30);
        let pick = if has(30) && !creds.user.is_empty() {
            30
        } else if has(2) {
            2
        } else if has(30) {
            return Err(kinded(io::ErrorKind::PermissionDenied, "need_user", tr!("rfb.needUser")));
        } else if has(1) {
            1
        } else {
            return err(tr!("rfb.authTypes", types = format!("{types:?}")));
        };
        crate::log!("security types {types:?} -> {pick}");
        w.write_all(&[pick])?;
        pick
    };

    APPLE.store(apple, Relaxed);
    progress("auth");
    match sec {
        1 => {}
        2 => vnc_auth(&mut r, &mut w, &creds.pass)?,
        30 => ard_auth(&mut r, &mut w, &creds.user, &creds.pass)?,
        t => return err(tr!("rfb.authType", kind = t)),
    }
    if sec != 1 || minor == 8 {
        if sec == 2 {
            r.get_ref().0.set_read_timeout(Some(ANSWER))?; // (not on `w`: on Windows a clone has its own)
        }
        let status = rd_u32(&mut r)?;
        r.get_ref().0.set_read_timeout(Some(QUIET))?;
        if status != 0 {
            let why = if minor == 8 { rd_reason(&mut r).unwrap_or_default() } else { String::new() };
            return Err(security_refusal(status, &why));
        }
    }

    // ClientInit (shared) / ServerInit
    progress("init");
    w.write_all(&[1])?;
    let width = rd_u16(&mut r)?;
    let height = rd_u16(&mut r)?;
    check_size(width as usize, height as usize)?;
    let pf = rd_vec(&mut r, 16)?;
    let n = rd_u32(&mut r)? as usize;
    if n > MAX_NAME {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "desktop name too long"));
    }
    let name_bytes = rd_vec(&mut r, n)?;
    let name = String::from_utf8_lossy(&name_bytes).into_owned();
    crate::log!("ServerInit {width}x{height} pf={pf:02x?} name={name:?}");
    let mut server_init = Vec::with_capacity(24 + n);
    server_init.extend_from_slice(&width.to_be_bytes());
    server_init.extend_from_slice(&height.to_be_bytes());
    server_init.extend_from_slice(&pf);
    server_init.extend_from_slice(&(n as u32).to_be_bytes());
    server_init.extend_from_slice(&name_bytes);
    Ok(Raw { reader: r, writer: w, width, height, name, server_init, ended: None, apple })
}

/// The most a server's desktop name may take (it declares up to 4 GB, allocated before reading).
const MAX_NAME: usize = 64 << 10;
/// The most a server's screen may be: wider than any monitor row people use, and no more
/// pixels than a few 8K displays (a 32-bit picture of it is ~400 MB).
pub const MAX_SIDE: usize = 32768;
pub const MAX_PIXELS: usize = 100 << 20;

/// A screen size from a server, before anything is allocated for it.
pub fn check_size(w: usize, h: usize) -> io::Result<()> {
    if w > MAX_SIDE || h > MAX_SIDE || w * h > MAX_PIXELS {
        return Err(io::Error::new(io::ErrorKind::InvalidData, tr!("rfb.tooLarge", width = w, height = h)));
    }
    Ok(())
}

/// An authenticated connection right after ServerInit, before any client setup.
pub struct Raw {
    pub reader: BufReader<Rx>,
    pub writer: TcpStream,
    pub width: u16,
    pub height: u16,
    pub name: String,
    /// The ServerInit message as received (to replay to a proxied client).
    pub server_init: Vec<u8>,
    /// Why the device ended the session, if it says (RDP).
    pub ended: Option<Arc<OnceLock<crate::rdp::Ended>>>,
    /// A Mac's own Screen Sharing.
    pub apple: bool,
}

/// Authenticate and stop after ServerInit (the web gateway relays from there).
pub fn open(addr: &str, creds: &Creds) -> io::Result<Raw> {
    open_within(addr, creds, QUIET)
}

/// `open`, giving up when the server hasn't said its first word within `greeting`.
pub fn open_within(addr: &str, creds: &Creds, greeting: Duration) -> io::Result<Raw> {
    crate::log!("open {addr}");
    let r = authenticate(addr, creds, greeting);
    if let Err(e) = &r {
        crate::log!("handshake failed: {e} [{}]", classify(e));
    }
    r
}

fn handshake(addr: &str, creds: &Creds) -> io::Result<Session> {
    let Raw { reader: r, writer: mut w, width, height, name, .. } = authenticate(addr, creds, QUIET)?;
    // SetPixelFormat + SetEncodings + first full update request, in one packet.
    let mut m = vec![0u8, 0, 0, 0];
    m.extend_from_slice(&PIXEL_FORMAT);
    m.extend_from_slice(&set_encodings(h264_ok(), 1000));
    m.extend_from_slice(&update_request(false, 0, 0, width, height));
    w.write_all(&m)?;

    Ok(Session { reader: r, writer: w, width, height, name })
}

/// Whether this viewer can decode H.264 (Windows, with a working Media Foundation decoder).
fn h264_ok() -> bool {
    #[cfg(windows)]
    return crate::h264dec_win::available();
    #[cfg(not(windows))]
    false
}

/// SetEncodings for what this viewer decodes. H.264 goes first when it can be decoded: Itda's
/// own sharing server then streams motion as video, a fraction of ZRLE's size; other servers
/// don't know it and pick ZRLE as before. With it, scaled video (the viewer scales smaller
/// pictures up) and, below full size, how large it shows the screen (`view_scale`, thousandths).
pub fn set_encodings(h264: bool, view_scale: u32) -> Vec<u8> {
    let encs = [ENC_ZRLE, ENC_COPYRECT, ENC_RAW, ENC_CURSOR, ENC_EXT_DESKTOP_SIZE, ENC_DESKTOP_SIZE, ENC_EXT_CLIPBOARD, ENC_ITDA_WIN_KEY];
    // How large it shows the screen (thousandths), with H.264 only, and below full size only.
    let view = (h264 && (1..1000).contains(&view_scale)).then(|| crate::enc::ENC_ITDA_VIEW_SCALE + view_scale as i32);
    let encs: Vec<i32> = h264.then_some(ENC_H264).into_iter().chain(encs).chain(h264.then_some(ENC_ITDA_SCALED_VIDEO)).chain(view).collect();
    let mut m = vec![2, 0];
    m.extend_from_slice(&(encs.len() as u16).to_be_bytes());
    for e in encs {
        m.extend_from_slice(&e.to_be_bytes());
    }
    m
}

pub fn update_request(incremental: bool, x: u16, y: u16, w: u16, h: u16) -> [u8; 10] {
    let [x0, x1] = x.to_be_bytes();
    let [y0, y1] = y.to_be_bytes();
    let [w0, w1] = w.to_be_bytes();
    let [h0, h1] = h.to_be_bytes();
    [3, incremental as u8, x0, x1, y0, y1, w0, w1, h0, h1]
}

fn vnc_auth(r: &mut impl Read, w: &mut impl Write, pass: &str) -> io::Result<()> {
    let mut ch = [0u8; 16];
    r.read_exact(&mut ch)?;
    w.write_all(&vnc_response(&ch, pass))
}

/// VNC authentication: DES-encrypt the challenge with the (bit-reversed, 8-byte) password.
/// The server side (`share`) computes the same and compares.
pub fn vnc_response(challenge: &[u8; 16], pass: &str) -> [u8; 16] {
    use des::cipher::{generic_array::GenericArray, BlockEncrypt, KeyInit};
    let mut out = *challenge;
    let mut key = [0u8; 8];
    for (k, b) in key.iter_mut().zip(pass.bytes()) {
        *k = b.reverse_bits();
    }
    let c = des::Des::new_from_slice(&key).unwrap();
    for blk in out.chunks_exact_mut(8) {
        c.encrypt_block(GenericArray::from_mut_slice(blk));
    }
    out
}

/// Apple Remote Desktop auth (type 30): DH key agreement, then
/// AES-128-ECB(MD5(shared secret)) over 64-byte username + 64-byte password.
fn ard_auth(r: &mut impl Read, w: &mut impl Write, user: &str, pass: &str) -> io::Result<()> {
    use aes::cipher::{generic_array::GenericArray, BlockEncrypt, KeyInit};
    use md5::{Digest, Md5};
    use num_bigint::BigUint;

    let g = BigUint::from(rd_u16(r)?);
    let klen = rd_u16(r)? as usize;
    // (A server's own key length: Apple's is 128. Zero or tiny would also panic modpow.)
    if !(16..=512).contains(&klen) {
        return Err(io::Error::new(io::ErrorKind::InvalidData, tr!("rfb.ardKeyLength")));
    }
    let p = BigUint::from_bytes_be(&rd_vec(r, klen)?);
    let server_pub = BigUint::from_bytes_be(&rd_vec(r, klen)?);
    if p <= BigUint::from(2u8) {
        return Err(io::Error::new(io::ErrorKind::InvalidData, tr!("rfb.ardKey")));
    }

    let mut xb = vec![0u8; klen];
    getrandom::getrandom(&mut xb).map_err(io::Error::other)?;
    let x = BigUint::from_bytes_be(&xb);
    let client_pub = g.modpow(&x, &p);
    let shared = server_pub.modpow(&x, &p);
    let key = Md5::digest(be_padded(&shared, klen));

    let mut cred = [0u8; 128];
    getrandom::getrandom(&mut cred).map_err(io::Error::other)?;
    put_cstr(&mut cred[..64], user);
    put_cstr(&mut cred[64..], pass);
    let aes = aes::Aes128::new(&key);
    for blk in cred.chunks_exact_mut(16) {
        aes.encrypt_block(GenericArray::from_mut_slice(blk));
    }
    let mut out = cred.to_vec();
    out.extend_from_slice(&be_padded(&client_pub, klen));
    w.write_all(&out)
}

fn be_padded(n: &num_bigint::BigUint, len: usize) -> Vec<u8> {
    let b = n.to_bytes_be();
    let mut v = vec![0; len.saturating_sub(b.len())];
    v.extend_from_slice(&b);
    v
}

fn put_cstr(dst: &mut [u8], s: &str) {
    let n = s.len().min(dst.len() - 1);
    dst[..n].copy_from_slice(&s.as_bytes()[..n]);
    dst[n] = 0;
}

#[cfg(test)]
mod tests {
    /// A frozen program still takes connections (its system does), and never speaks.
    #[test]
    fn a_silent_server_is_given_up_on_in_the_time_allowed() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let creds = super::Creds { user: String::new(), pass: String::new() };
        let at = std::time::Instant::now();
        let e = super::open_within(&listener.local_addr().unwrap().to_string(), &creds, std::time::Duration::from_millis(300)).err().expect("opened");
        assert_eq!(super::classify(&e), "timeout");
        assert!(at.elapsed() < std::time::Duration::from_secs(5), "{:?}", at.elapsed());
    }

    #[test]
    fn opening_distinguishes_a_closed_socket_from_an_rfb_refusal() {
        use std::io::{Read, Write};
        use std::net::TcpListener;

        for (reply, expected) in [
            (None, "reset"),
            (Some("access restricted"), "rfb_refused"),
            (Some("The person at this PC declined"), "declined"),
        ] {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = listener.local_addr().unwrap().to_string();
            let server = std::thread::spawn(move || {
                let (mut socket, _) = listener.accept().unwrap();
                if let Some(reason) = reply {
                    socket.write_all(b"RFB 003.008\n").unwrap();
                    socket.read_exact(&mut [0; 12]).unwrap();
                    socket.write_all(&[0]).unwrap();
                    socket.write_all(&(reason.len() as u32).to_be_bytes()).unwrap();
                    socket.write_all(reason.as_bytes()).unwrap();
                }
            });
            let credentials = super::Creds { user: String::new(), pass: String::new() };
            let error = super::open(&addr, &credentials).err().expect("screen should not open");
            server.join().unwrap();
            assert_eq!(super::classify(&error), expected);
        }
    }

    /// The name's length comes from the server: a huge one is refused, not allocated.
    #[test]
    fn a_huge_desktop_name_is_refused() {
        use std::io::{Read, Write};
        for (declared, ok) in [(4u32, true), (super::MAX_NAME as u32 + 1, false), (u32::MAX, false)] {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = listener.local_addr().unwrap().to_string();
            let server = std::thread::spawn(move || {
                let (mut s, _) = listener.accept().unwrap();
                s.write_all(b"RFB 003.008\n").unwrap();
                s.read_exact(&mut [0; 12]).unwrap();
                s.write_all(&[1, 1]).unwrap(); // no authentication
                s.read_exact(&mut [0; 1]).unwrap();
                s.write_all(&[0; 4]).unwrap();
                s.read_exact(&mut [0; 1]).unwrap();
                s.write_all(&[2, 0, 1, 0]).unwrap();
                s.write_all(&[32, 24, 0, 1, 0, 255, 0, 255, 0, 255, 16, 8, 0, 0, 0, 0]).unwrap();
                s.write_all(&declared.to_be_bytes()).unwrap();
                s.write_all(b"test").unwrap();
            });
            let opened = super::open(&addr, &super::Creds { user: String::new(), pass: String::new() });
            server.join().unwrap();
            match opened {
                Ok(raw) => assert!(ok && raw.name == "test"),
                Err(e) => assert!(!ok && e.kind() == std::io::ErrorKind::InvalidData, "{declared}: {e}"),
            }
        }
    }

    #[test]
    fn h264_goes_first_only_when_asked() {
        let ids = |m: Vec<u8>| -> Vec<i32> {
            assert_eq!(m[..2], [2, 0]);
            assert_eq!(u16::from_be_bytes([m[2], m[3]]) as usize * 4, m.len() - 4);
            m[4..].chunks_exact(4).map(|c| i32::from_be_bytes([c[0], c[1], c[2], c[3]])).collect()
        };
        let plain = ids(super::set_encodings(false, 500));
        assert_eq!(plain[0], super::ENC_ZRLE);
        assert!(plain.contains(&super::ENC_ITDA_WIN_KEY) && super::ENC_ITDA_WIN_KEY.to_be_bytes() == *b"ITDK");
        assert!(!plain.contains(&super::ENC_H264) && !plain.contains(&super::ENC_ITDA_SCALED_VIDEO));
        let video = ids(super::set_encodings(true, 1000));
        assert_eq!(video[0], super::ENC_H264);
        assert_eq!(video[1..video.len() - 1], plain[..]);
        assert_eq!(video.last(), Some(&super::ENC_ITDA_SCALED_VIDEO), "scaled video only with H.264");
        assert_eq!(super::ENC_ITDA_SCALED_VIDEO.to_be_bytes(), *b"ITDS");
        // A view scale goes last, with H.264 only.
        let small = ids(super::set_encodings(true, 334));
        assert_eq!(small[..video.len()], video[..]);
        assert_eq!(small[video.len()..], [crate::enc::ENC_ITDA_VIEW_SCALE + 334]);
    }

    #[test]
    fn server_screen_sizes_are_bounded() {
        assert!(super::check_size(5120, 2880).is_ok());
        assert!(super::check_size(15360, 4320).is_ok()); // three 5K side by side
        assert!(super::check_size(65535, 65535).is_err());
        assert!(super::check_size(40000, 10).is_err());
    }

    #[test]
    fn screen_recording_refusal_has_a_stable_kind() {
        use super::*;
        let message = "Screen Recording permission is needed";
        for denied in [
            security_refusal(SCREEN_RECORDING_DENIED, message),
            security_refusal(1, &format!("{message}{LEGACY_SCREEN_RECORDING_SUFFIX}")),
        ] {
            assert_eq!(classify(&denied), "hp_screen_denied");
            assert_eq!(denied.to_string(), message);
            assert!(!auth_failed(&denied));
        }
        assert_ne!(classify(&security_refusal(1, message)), "hp_screen_denied");
        assert!(auth_failed(&security_refusal(1, "Authentication failed")));
    }

    #[test]
    fn apple_auth_rejects_bad_keys_instead_of_panicking() {
        for (klen, p) in [(0u16, vec![]), (8, vec![0u8; 8]), (128, vec![0u8; 128])] {
            let mut msg = vec![0, 2];
            msg.extend_from_slice(&klen.to_be_bytes());
            msg.extend_from_slice(&p);
            msg.extend_from_slice(&vec![1u8; klen as usize]);
            let r = super::ard_auth(&mut std::io::Cursor::new(msg), &mut Vec::new(), "me", "secret");
            assert!(r.is_err(), "klen {klen}");
        }
    }
}
