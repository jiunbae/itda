//! Connect by code: see and control a computer somewhere else with nothing but a one-time code
//! shown on its screen: no account, address or VPN. Off until the person turns it on.
//!
//! The code is a secret both sides turn into the same two keys (a slow hash, `keys`): one for
//! the computer that shows it, one for whoever types it. Each side only talks to the other's
//! key, so holding the code is what lets someone ask, and nobody in between can pose as either.
//! The person at the computer still answers "allow?" before anything is shown.
//!
//! Finding each other needs somebody both can reach: the public servers of number 0 (n0), who
//! make the library (iroh). They see both internet addresses, the one-time public keys and when;
//! never the code, and what passes through them while the two sides meet is encrypted for the
//! other side. That's only for meeting: once the two have a direct path, the way to those servers
//! is shut for good (`Gate`), before anything of the screen is sent. Where no direct path can be
//! made the connection is refused, and when one is lost it ends.
//!
//! One code lets one connection in, within LIFE. It ends with that connection.
//!
//! On the wire: QUIC. The first stream is a line of JSON from the viewer (its name) and one back
//! (allowed or not, this computer's name, and a password made for this connection). It stays open
//! as long as the connection: its end is how either side says goodbye (`Kept`). Each later
//! stream is a zero byte from the viewer (a stream only exists for the other side once something
//! is sent on it, and in RFB the server speaks first), then one RFB connection to the sharing
//! server (server.rs).

use iroh::endpoint::{presets, Connection, RecvStream, SendStream};
use iroh::{Endpoint, EndpointAddr, EndpointId, SecretKey};
use serde::{Deserialize, Serialize};
use std::future::Future;
use std::io;
use std::net::{IpAddr, SocketAddr};
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::time::timeout;
use zeroize::Zeroizing;

const ALPN: &[u8] = b"itda-code/1";
/// How long a code can be used.
pub const LIFE: Duration = Duration::from_secs(10 * 60);
/// Reaching n0's servers from here.
const ONLINE: Duration = Duration::from_secs(15);
/// Finding the computer that shows the code.
const FIND: Duration = Duration::from_secs(25);
/// n0's address book, and where its relays are.
const N0: [&str; 2] = [".iroh.link", ".iroh.network"];
/// Making a direct path once the two have met.
const DIRECT: Duration = Duration::from_secs(12);
/// A direct path lost for this long ends the connection.
const DIRECT_LOST: Duration = Duration::from_secs(15);
const HELLO: Duration = Duration::from_secs(10);
/// The viewer's windows over one code connection (a window per display, a reconnection).
const MAX_STREAMS: usize = 16;

// ---------------------------------------------------------------- the code

/// Crockford's base 32: no I, L, O or U.
const ALPHABET: &[u8; 32] = b"0123456789ABCDEFGHJKMNPQRSTVWXYZ";
/// 11 random characters (55 bits) and one that catches a mistyped one.
const LEN: usize = 12;

fn check(body: &[u8]) -> u8 {
    // Weighted by odd numbers, so any one wrong character and most swaps change it.
    let sum: usize = body.iter().enumerate().map(|(i, c)| (2 * i + 1) * ALPHABET.iter().position(|a| a == c).unwrap_or(0)).sum();
    ALPHABET[sum % 32]
}

pub fn new_code() -> io::Result<Zeroizing<String>> {
    let mut b = [0u8; LEN - 1];
    getrandom::getrandom(&mut b).map_err(io::Error::from)?;
    let mut c: Vec<u8> = b.iter().map(|x| ALPHABET[(x & 31) as usize]).collect();
    c.push(check(&c));
    Ok(Zeroizing::new(String::from_utf8(c).unwrap_or_default()))
}

/// "K7M2-9QXD-4TPA": how it's shown.
pub fn shown(code: &str) -> String {
    code.as_bytes().chunks(4).map(|c| String::from_utf8_lossy(c).into_owned()).collect::<Vec<_>>().join("-")
}

/// What was typed as a code: any case, spaces and dashes, and O for 0 or I and L for 1. None
/// when it can't be one.
pub fn typed(s: &str) -> Option<Zeroizing<String>> {
    let mut out = Zeroizing::new(String::new());
    for c in s.chars() {
        match c.to_ascii_uppercase() {
            ' ' | '-' | '\u{2010}'..='\u{2015}' | '\t' | '\r' | '\n' => {}
            'O' => out.push('0'),
            'I' | 'L' => out.push('1'),
            c if c.is_ascii() && ALPHABET.contains(&(c as u8)) => out.push(c),
            _ => return None,
        }
    }
    let b = out.as_bytes();
    (b.len() == LEN && check(&b[..LEN - 1]) == b[LEN - 1]).then_some(out)
}

struct Keys {
    /// The computer that shows the code.
    host: SecretKey,
    /// Whoever typed it.
    guest: SecretKey,
}

/// Slow on purpose: n0 sees the public keys, and trying codes against them must stay hopeless
/// for longer than a code lives.
fn keys(code: &str) -> Keys {
    const ROUNDS: std::num::NonZeroU32 = std::num::NonZeroU32::new(600_000).unwrap();
    let mut out = Zeroizing::new([0u8; 64]);
    ring::pbkdf2::derive(ring::pbkdf2::PBKDF2_HMAC_SHA512, ROUNDS, b"itda connect by code v1", code.as_bytes(), &mut *out);
    let half = |n: usize| {
        let mut k = Zeroizing::new([0u8; 32]);
        k.copy_from_slice(&out[n..n + 32]);
        SecretKey::from_bytes(&k)
    };
    Keys { host: half(0), guest: half(32) }
}

// ---------------------------------------------------------------- shared by both sides

/// Stops a connection from outside: `stop()` once, seen by everything holding it.
#[derive(Default)]
pub struct Stop {
    on: AtomicBool,
    wake: tokio::sync::Notify,
}

impl Stop {
    pub fn stop(&self) {
        self.on.store(true, Relaxed);
        self.wake.notify_one(); // (kept for the one waiter if it isn't waiting yet)
    }
    pub fn stopped(&self) -> bool {
        self.on.load(Relaxed)
    }
}

fn fail(class: &'static str, text: impl Into<String>) -> io::Error {
    crate::rfb::kinded(io::ErrorKind::Other, class, text)
}

fn other(e: impl std::fmt::Display) -> io::Error {
    io::Error::other(e.to_string())
}

/// The connection and this side's half of its first stream. QUIC's own goodbye goes out once, on
/// the oldest path: the relay's, shut by then. So the first stream is ended instead, which goes
/// the direct way and is made sure of.
type Kept = Arc<Mutex<Option<(Connection, SendStream)>>>;

async fn goodbye(kept: Kept) {
    let Some((c, mut tx)) = kept.lock().unwrap().take() else { return };
    let _ = tx.finish();
    if c.close_reason().is_none() {
        let _ = timeout(Duration::from_secs(1), tx.stopped()).await; // (heard)
    }
}

/// The only way out to n0's servers: a proxy inside this program that everything iroh sends them
/// over the web (address book, relays) has to go through. Shut, whatever iroh does later (a relay
/// connection has no other end, and iroh would send the screen over it if the direct path went)
/// nothing gets there.
#[derive(Default)]
struct Gate {
    door: Option<std::net::TcpListener>,
    /// The connection made, for a last word when it ends.
    kept: Kept,
    shut: tokio_util::sync::CancellationToken,
}

impl Gate {
    fn new() -> io::Result<(Gate, SocketAddr)> {
        let l = std::net::TcpListener::bind(("127.0.0.1", 0))?;
        l.set_nonblocking(true)?;
        let at = l.local_addr()?;
        Ok((Gate { door: Some(l), kept: Kept::default(), shut: Default::default() }, at))
    }

    /// Let connections through until `shut`.
    fn open(&mut self) -> io::Result<()> {
        let Some(l) = self.door.take() else { return Ok(()) };
        let (l, shut) = (tokio::net::TcpListener::from_std(l)?, self.shut.clone());
        tokio::spawn(async move {
            let mut open = tokio::task::JoinSet::new();
            loop {
                let s = tokio::select! {
                    _ = shut.cancelled() => break,
                    s = l.accept() => s,
                };
                while open.try_join_next().is_some() {}
                match s {
                    Ok((s, _)) if open.len() < 64 => {
                        open.spawn(async move {
                            let _ = Gate::through(s).await;
                        });
                    }
                    Ok(_) => {}
                    Err(_) => tokio::time::sleep(Duration::from_millis(100)).await,
                }
            }
            drop(open);
            // The port stays taken until the end, so no other program can stand in for the gate.
            loop {
                if l.accept().await.is_err() {
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
            }
        });
        Ok(())
    }

    /// One `CONNECT host:443`, to n0 only: another program here gets nowhere else with it.
    async fn through(mut s: tokio::net::TcpStream) -> io::Result<()> {
        let mut head = Vec::new();
        timeout(HELLO, async {
            while !head.ends_with(b"\r\n\r\n") {
                if head.len() > 4096 {
                    return Err(other("too long"));
                }
                head.push(s.read_u8().await?);
            }
            Ok(())
        })
        .await
        .map_err(other)??;
        let Some(host) = Gate::allowed(&head) else {
            return s.write_all(b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\n\r\n").await;
        };
        let mut to = timeout(HELLO, tokio::net::TcpStream::connect((host.as_str(), 443))).await.map_err(other)??;
        let _ = (s.set_nodelay(true), to.set_nodelay(true));
        s.write_all(b"HTTP/1.1 200 OK\r\n\r\n").await?;
        tokio::io::copy_bidirectional(&mut s, &mut to).await.map(|_| ())
    }

    fn allowed(head: &[u8]) -> Option<String> {
        let line = std::str::from_utf8(head).ok()?.lines().next()?;
        let host = line.strip_prefix("CONNECT ")?.split(' ').next()?.strip_suffix(":443")?.trim_end_matches('.').to_ascii_lowercase();
        (N0.iter().any(|n| host.ends_with(n)) && host.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'-')).then_some(host)
    }

    /// The two have met: nothing goes to n0 from here on.
    async fn shut(&self, ep: &Endpoint) {
        self.shut.cancel();
        if let Ok(book) = ep.address_lookup() {
            book.clear();
        }
        // iroh also keeps a UDP connection to a relay, to see how this network looks from there.
        // It ends with the next full look around, which a changed list of relays brings on, but
        // an empty one doesn't: so a relay that is nowhere takes the others' place.
        let nowhere: iroh::RelayUrl = "https://nowhere.invalid".parse().expect("an address");
        ep.insert_relay(nowhere.clone(), Arc::new(iroh::RelayConfig::new(nowhere, None))).await;
        for relay in iroh::RelayMode::Default.relay_map().urls::<Vec<_>>() {
            ep.remove_relay(&relay).await;
        }
    }
}

impl Drop for Gate {
    fn drop(&mut self) {
        self.shut.cancel();
    }
}

/// An endpoint that finds others through n0's servers. A computer that shows a code is written
/// in their address book (`publish`) with the name of its relay, not its addresses. Nothing is
/// asked of the router, and names are looked up the way this computer does it, nowhere else.
fn through_n0(key: SecretKey, publish: bool, gate: SocketAddr) -> iroh::endpoint::Builder {
    use iroh::address_lookup::{PkarrPublisher, PkarrResolver};
    let names = iroh::dns::DnsResolver::builder().with_system_defaults().disable_fallback().build();
    let b = Endpoint::builder(presets::Minimal)
        .secret_key(key)
        .alpns(vec![ALPN.to_vec()])
        .relay_mode(iroh::RelayMode::Default)
        .dns_resolver(names)
        .proxy_url(format!("http://{gate}").parse().expect("an address"))
        .portmapper_config(iroh::endpoint::PortmapperConfig::Disabled);
    if publish { b.address_lookup(PkarrPublisher::n0_dns()) } else { b.address_lookup(PkarrResolver::n0_dns()) }
}

/// Run `work` with the endpoint `make` describes (and the other side's public key), on a thread
/// of its own, until it ends or `stop`; the other side is told either way.
fn run<F>(stop: Arc<Stop>, make: impl FnOnce() -> io::Result<(iroh::endpoint::Builder, EndpointId, Gate)> + Send + 'static, work: impl FnOnce(Endpoint, EndpointId, Gate) -> F + Send + 'static, done: impl FnOnce(io::Result<()>) + Send + 'static)
where
    F: Future<Output = io::Result<()>>,
{
    std::thread::spawn(move || {
        // (The keys take a moment to make: here, not on the caller's thread.)
        let made = make();
        let stop2 = stop.clone();
        let (end, ended) = tokio::sync::oneshot::channel();
        let all = async move {
            let mut ep = None;
            let r = async {
                let (make, other_side, mut gate) = made?;
                gate.open()?;
                let kept = gate.kept.clone();
                let ep = ep.insert(tokio::select! {
                    r = make.bind() => r.map_err(other)?,
                    _ = stop2.wake.notified() => return Ok(()),
                });
                let r = tokio::select! {
                    r = work(ep.clone(), other_side, gate) => r,
                    _ = stop2.wake.notified() => Ok(()),
                };
                goodbye(kept).await;
                r
            }
            .await;
            stop2.on.store(true, Relaxed);
            let _ = end.send(r);
            // (Its own goodbyes have nowhere to go by now; nobody waits for them.)
            if let Some(ep) = ep {
                let _ = timeout(Duration::from_secs(3), ep.close()).await;
            }
        };
        let rt = match tokio::runtime::Builder::new_current_thread().enable_all().build() {
            Ok(rt) => rt,
            Err(e) => return done(Err(e)),
        };
        rt.block_on(async {
            tokio::join!(all, async { done(ended.await.unwrap_or(Ok(()))) });
        });
        // (An "allow?" question still up closes by itself; don't wait for it.)
        rt.shutdown_background();
    });
}

async fn online(ep: &Endpoint) -> io::Result<()> {
    timeout(ONLINE, ep.online()).await.map_err(|_| fail("code_offline", tr!("code.err.offline")))
}

fn is_online(ep: &Endpoint) -> bool {
    use iroh::Watcher;
    ep.home_relay_status().get().iter().any(|r| r.is_connected())
}

/// Whether what is sent now goes straight to the other device.
fn direct(c: &Connection) -> bool {
    c.paths().iter().any(|p| p.is_selected() && !p.is_relay())
}

async fn becomes_direct(c: &Connection, within: Duration) -> bool {
    timeout(within, async {
        while !direct(c) {
            if c.close_reason().is_some() {
                return false;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        true
    })
    .await
    .unwrap_or(false)
}

/// Ends when `c` closes, the other side says goodbye on the first stream, or there has been no
/// direct path for DIRECT_LOST.
async fn ended(c: &Connection, first: &mut RecvStream) -> io::Error {
    let mut more = [0u8; 16];
    loop {
        tokio::select! {
            r = first.read(&mut more) => if !matches!(r, Ok(Some(_))) {
                return fail("lost", tr!("code.err.lost"));
            },
            _ = c.closed() => return fail("lost", tr!("code.err.lost")),
            _ = tokio::time::sleep(Duration::from_secs(1)) => {}
        }
        if !direct(c) && !becomes_direct(c, DIRECT_LOST).await {
            c.close(2u32.into(), b"no direct path");
            return fail("code_relay", tr!("code.err.relay"));
        }
    }
}

#[derive(Serialize, Deserialize, Default, Clone, Debug)]
#[serde(default)]
pub struct Hello {
    pub name: String,
    /// "mac" | "windows"
    pub os: String,
    ok: bool,
    /// Why not: "declined" | "screen".
    why: String,
    pass: String,
}

impl Hello {
    pub fn new(name: String, os: &str) -> Hello {
        Hello { name, os: os.into(), ..Hello::default() }
    }
    /// The other side's words, fit to show: one short line without control characters.
    fn plain(mut self) -> Hello {
        self.name = self.name.chars().filter(|c| !c.is_control() && !is_direction(*c)).take(40).collect::<String>().trim().to_string();
        if !["mac", "windows"].contains(&self.os.as_str()) {
            self.os.clear();
        }
        self
    }
}

/// Marks that turn text around, which could make a name read as something else.
fn is_direction(c: char) -> bool {
    matches!(c, '\u{200b}'..='\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}' | '\u{feff}')
}

async fn write_line(s: &mut SendStream, h: &Hello) -> io::Result<()> {
    let mut b = Zeroizing::new(serde_json::to_vec(h).map_err(other)?);
    b.push(b'\n');
    s.write_all(&b).await.map_err(other)
}

async fn read_line(r: &mut RecvStream) -> io::Result<Hello> {
    let mut b = Zeroizing::new(Vec::new());
    loop {
        let mut one = [0u8; 1];
        r.read_exact(&mut one).await.map_err(other)?;
        match one[0] {
            b'\n' => return Ok(serde_json::from_slice::<Hello>(&b).map_err(other)?.plain()),
            _ if b.len() >= 2048 => return Err(other("line too long")),
            c => b.push(c),
        }
    }
}

/// One RFB connection between a local socket and the other device, until either side ends.
async fn pipe(tcp: tokio::net::TcpStream, mut tx: SendStream, mut rx: RecvStream) {
    let _ = tcp.set_nodelay(true);
    let (mut from, mut to) = tcp.into_split();
    let out = async {
        let mut b = vec![0u8; 64 * 1024];
        while let Ok(n @ 1..) = from.read(&mut b).await {
            if tx.write_all(&b[..n]).await.is_err() {
                break;
            }
        }
    };
    let back = async {
        let mut b = vec![0u8; 64 * 1024];
        while let Ok(Some(n)) = rx.read(&mut b).await {
            if to.write_all(&b[..n]).await.is_err() {
                break;
            }
        }
    };
    tokio::select! { _ = out => {}, _ = back => {} }
    let _ = tx.finish();
    let _ = rx.stop(0u32.into());
}

fn async_tcp(s: std::net::TcpStream) -> io::Result<tokio::net::TcpStream> {
    s.set_nonblocking(true)?;
    tokio::net::TcpStream::from_std(s)
}

// ---------------------------------------------------------------- the computer that is seen

/// What the shared computer does for a code connection.
pub trait Computer: Send + Sync + 'static {
    /// Ask the person here; `over` says when it's too late for an answer.
    fn allow(&self, who: &str, from: Option<IpAddr>, over: Box<dyn Fn() -> bool + Send>) -> bool;
    /// A new RFB connection to this screen, signed in to with `pass`.
    fn screen(&self, from: Option<SocketAddr>, pass: &str) -> io::Result<std::net::TcpStream>;
    /// Whether the screen can be shown at all.
    fn ready(&self) -> io::Result<()>;
}

#[derive(Clone, Debug, PartialEq)]
pub enum Shown {
    /// The code can be used now.
    Ready,
    Asking(String),
    Live(String),
}

fn peer(c: &Connection) -> Option<SocketAddr> {
    c.paths().iter().find(|p| p.is_selected()).and_then(|p| match p.remote_addr() {
        iroh::TransportAddr::Ip(a) => Some(*a),
        _ => None,
    })
}

/// A connection, its first stream, and what the viewer said on it.
type Guest = (Connection, SendStream, RecvStream, Hello);

/// The one who typed the code, over a direct path, with their first line. Several are heard at
/// once, so one that stalls doesn't keep the right one out.
async fn guest_in(ep: &Endpoint, guest: EndpointId) -> io::Result<Guest> {
    let mut trying = tokio::task::JoinSet::new();
    loop {
        tokio::select! {
            i = ep.accept() => {
                let Some(i) = i else { return Err(fail("lost", tr!("code.err.lost"))) };
                if trying.len() < 16 {
                    trying.spawn(one_in(i, guest));
                } else {
                    i.refuse();
                }
            }
            Some(r) = trying.join_next() => if let Ok(Some(found)) = r {
                return Ok(found);
            },
        }
    }
}

async fn one_in(i: iroh::endpoint::Incoming, guest: EndpointId) -> Option<Guest> {
    let c = timeout(HELLO, i).await.ok()?.ok()?;
    if c.remote_id() != guest {
        crate::log!("code: refused a device without the code");
        c.close(1u32.into(), b"");
        return None;
    }
    if !becomes_direct(&c, DIRECT).await {
        crate::log!("code: no direct path to the viewer");
        c.close(2u32.into(), b"no direct path");
        return None;
    }
    let hello = timeout(HELLO, async {
        let (tx, mut rx) = c.accept_bi().await.map_err(other)?;
        let h = read_line(&mut rx).await?;
        Ok::<_, io::Error>((tx, rx, h))
    });
    match hello.await {
        Ok(Ok((tx, rx, h))) => Some((c, tx, rx, h)),
        _ => {
            c.close(1u32.into(), b"");
            None
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn host_on(ep: &Endpoint, gate: Gate, guest: EndpointId, me: Hello, pc: Arc<dyn Computer>, life: Duration, stop: Arc<Stop>, tell: &(dyn Fn(Shown) + Send + Sync)) -> io::Result<()> {
    tell(Shown::Ready);
    let Ok(r) = timeout(life, guest_in(ep, guest)).await else { return Err(fail("code_expired", tr!("code.err.expired"))) };
    let (c, tx, mut rx, hello) = r?;
    *gate.kept.lock().unwrap() = Some((c.clone(), tx));
    gate.shut(ep).await;
    let from = peer(&c);
    let who = if hello.name.is_empty() { tr!("code.someone").to_string() } else { hello.name };
    tell(Shown::Asking(who.clone()));
    let (pc2, who2, gone) = (pc.clone(), who.clone(), Arc::new(AtomicBool::new(false)));
    let gone2 = gone.clone();
    let until = std::time::Instant::now() + crate::server::ASK_TIME;
    let ask = tokio::task::spawn_blocking(move || {
        pc2.allow(&who2, from.map(|a| a.ip()), Box::new(move || stop.stopped() || gone2.load(Relaxed) || std::time::Instant::now() >= until))
    });
    let yes = tokio::select! {
        r = ask => r.unwrap_or(false),
        e = ended(&c, &mut rx) => {
            gone.store(true, Relaxed); // (takes the question away)
            return Err(e);
        }
    };
    let mut answer = Hello { ok: yes, why: if yes { "" } else { "declined" }.into(), ..me };
    let screen = if yes { pc.ready() } else { Ok(()) };
    if screen.is_err() {
        (answer.ok, answer.why) = (false, "screen".into());
    }
    if answer.ok {
        let p = new_code()?;
        answer.pass = p[..8].to_string(); // (all that VNC's login looks at)
    } else {
        // (Nothing about this computer for someone it said no to.)
        answer.name.clear();
    }
    // (The goodbye waits until the answer has arrived.)
    let kept = gate.kept.lock().unwrap().take();
    if let Some((c, mut tx)) = kept {
        let r = write_line(&mut tx, &answer).await;
        *gate.kept.lock().unwrap() = Some((c, tx));
        r.map_err(|_| fail("lost", tr!("code.err.lost")))?;
    }
    if !answer.ok {
        screen?;
        return Err(fail("code_declined", tr!("code.err.youDeclined")));
    }
    tell(Shown::Live(who));
    let pass = Zeroizing::new(answer.pass);
    let streams = Arc::new(tokio::sync::Semaphore::new(MAX_STREAMS));
    let serve = async {
        let mut open = tokio::task::JoinSet::new();
        while let Ok((tx, mut rx)) = c.accept_bi().await {
            while open.try_join_next().is_some() {}
            let Ok(place) = streams.clone().try_acquire_owned() else { continue };
            if !matches!(timeout(HELLO, rx.read_exact(&mut [0u8; 1])).await, Ok(Ok(()))) {
                continue;
            }
            match pc.screen(from, &pass).and_then(async_tcp) {
                Ok(s) => {
                    open.spawn(async move {
                        let _place = place;
                        pipe(s, tx, rx).await;
                    });
                }
                Err(e) => crate::log!("code: no screen: {e}"),
            }
        }
        std::future::pending::<()>().await
    };
    tokio::select! {
        _ = ended(&c, &mut rx) => Ok(()), // (the viewer left: the usual end)
        _ = serve => Ok(()),
    }
}

/// Show `code` until it is used, or its time is up. `tell` hears how it goes, `done` the end.
pub fn host(code: Zeroizing<String>, me: Hello, pc: Arc<dyn Computer>, stop: Arc<Stop>, tell: impl Fn(Shown) + Send + Sync + 'static, done: impl FnOnce(io::Result<()>) + Send + 'static) {
    let flag = stop.clone();
    let make = move || {
        let (k, (gate, at)) = (keys(&code), Gate::new()?);
        Ok((through_n0(k.host, true, at), k.guest.public(), gate))
    };
    run(stop, make, move |ep, guest, gate| async move {
        online(&ep).await?;
        host_on(&ep, gate, guest, me, pc, LIFE, flag, &tell).await
    }, done);
}

// ---------------------------------------------------------------- the viewer

/// The other computer, reachable on this one's loopback.
#[derive(Clone, Debug)]
pub struct Joined {
    pub port: u16,
    pub pass: String,
    pub name: String,
    pub os: String,
}

#[derive(Clone, Debug)]
pub enum Joining {
    /// Found; the person there is being asked.
    Asking,
    Open(Joined),
}

async fn join_on(ep: &Endpoint, gate: Gate, to: EndpointAddr, me: Hello, tell: &(dyn Fn(Joining) + Send + Sync)) -> io::Result<()> {
    let c = match timeout(FIND, ep.connect(to, ALPN)).await {
        Ok(Ok(c)) => c,
        Ok(Err(e)) => {
            crate::log!("code: not found: {e}");
            return Err(fail("code_none", tr!("code.err.none")));
        }
        Err(_) => return Err(fail("code_none", tr!("code.err.none"))),
    };
    if !becomes_direct(&c, DIRECT).await {
        c.close(2u32.into(), b"no direct path");
        return Err(fail("code_relay", tr!("code.err.relay")));
    }
    let (mut tx, mut rx) = c.open_bi().await.map_err(other)?;
    write_line(&mut tx, &me).await?;
    *gate.kept.lock().unwrap() = Some((c.clone(), tx));
    gate.shut(ep).await;
    tell(Joining::Asking);
    let answer = timeout(crate::server::ASK_TIME + Duration::from_secs(15), read_line(&mut rx)).await;
    let answer = match answer {
        Ok(Ok(a)) => a,
        Ok(Err(_)) => return Err(fail("lost", tr!("code.err.lost"))),
        Err(_) => return Err(fail("code_declined", tr!("code.err.noAnswer"))),
    };
    if !answer.ok {
        c.close(0u32.into(), b"");
        return Err(if answer.why == "screen" { fail("code_screen", tr!("code.err.screen")) } else { fail("code_declined", tr!("code.err.declined")) });
    }
    let l = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await?;
    tell(Joining::Open(Joined { port: l.local_addr()?.port(), pass: answer.pass, name: answer.name, os: answer.os }));
    let take = async {
        let mut open = tokio::task::JoinSet::new();
        loop {
            let Ok((s, _)) = l.accept().await else {
                tokio::time::sleep(Duration::from_millis(200)).await;
                continue;
            };
            while open.try_join_next().is_some() {}
            if open.len() >= MAX_STREAMS {
                continue;
            }
            let c = c.clone();
            open.spawn(async move {
                let Ok((mut tx, rx)) = c.open_bi().await else { return };
                if tx.write_all(&[0]).await.is_ok() {
                    pipe(s, tx, rx).await;
                }
            });
        }
    };
    tokio::select! {
        e = ended(&c, &mut rx) => Err(e),
        _ = take => Ok(()),
    }
}

/// Open the computer showing `code`. Until `stop`, it answers at `Joined::port` here.
pub fn join(code: Zeroizing<String>, me: Hello, stop: Arc<Stop>, tell: impl Fn(Joining) + Send + Sync + 'static, done: impl FnOnce(io::Result<()>) + Send + 'static) {
    let make = move || {
        let (k, (gate, at)) = (keys(&code), Gate::new()?);
        Ok((through_n0(k.guest, false, at), k.host.public(), gate))
    };
    run(stop, make, move |ep, host, gate| async move {
        // (No waiting for a relay of its own: the other computer's is enough to reach it.)
        let r = join_on(&ep, gate, EndpointAddr::from(host), me, &tell).await;
        match r {
            Err(e) if crate::rfb::classify(&e) == "code_none" && !is_online(&ep) => Err(fail("code_offline", tr!("code.err.offline"))),
            r => r,
        }
    }, done);
}

/// The computer opened with a code: a connection for as long as it lasts, never in the address
/// book.
static OPEN: Mutex<Option<crate::store::Host>> = Mutex::new(None);

pub fn set_open(h: Option<crate::store::Host>) {
    *OPEN.lock().unwrap() = h;
}

pub fn open() -> Option<crate::store::Host> {
    OPEN.lock().unwrap().clone()
}

/// Whether connection `id` is the one opened with a code.
pub fn is_open(id: &str) -> bool {
    OPEN.lock().unwrap().as_ref().is_some_and(|h| h.id == id)
}

/// The one connection of a kind at a time (one code shown, one opened): its number, and how to
/// end it. A late word from an earlier one is told apart by the number.
#[derive(Default)]
pub struct Slot(Mutex<(u64, Option<Arc<Stop>>)>);

impl Slot {
    pub const fn new() -> Slot {
        Slot(Mutex::new((0, None)))
    }
    /// Ends the one before.
    pub fn begin(&self) -> (u64, Arc<Stop>) {
        let mut s = self.0.lock().unwrap();
        if let Some(old) = s.1.take() {
            old.stop();
        }
        let stop = Arc::new(Stop::default());
        *s = (s.0 + 1, Some(stop.clone()));
        (s.0, stop)
    }
    pub fn end(&self) {
        let mut s = self.0.lock().unwrap();
        s.0 += 1;
        if let Some(old) = s.1.take() {
            old.stop();
        }
    }
    pub fn is(&self, n: u64) -> bool {
        self.0.lock().unwrap().0 == n
    }
}

#[cfg(test)]
#[path = "code_tests.rs"]
mod tests;
