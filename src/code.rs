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
//! other side. That's only for meeting (`meet_*`): once the two have a direct path, everything that
//! talks to those servers is closed for good, and a new connection is made that knows nothing but
//! the other's internet address (`move_out`). All that follows, the names and the question
//! included, goes over that one. Where no direct path can be made the connection is refused, and
//! when it is lost it ends.
//!
//! One code lets one connection in, within LIFE. It ends with that connection.
//!
//! On the wire: QUIC. While meeting, one byte each way: "I see you directly". In the connection
//! after it, the first stream is a line of JSON from the viewer (its name) and one back (allowed
//! or not, this computer's name, and a password made for this connection). Each later
//! stream is a zero byte from the viewer (a stream only exists for the other side once something
//! is sent on it, and in RFB the server speaks first), then one RFB connection to the sharing
//! server (server.rs).

use iroh::endpoint::{presets, Connection, RecvStream, SendStream};
use iroh::dns::{BoxIter, DnsError, TxtRecordData};
use iroh::{Endpoint, EndpointAddr, EndpointId, SecretKey};
use serde::{Deserialize, Serialize};
use std::future::Future;
use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::time::timeout;
use zeroize::Zeroizing;

/// The meeting, through n0's servers.
const MEET: &[u8] = b"itda-meet/1";
/// The connection itself, straight to the other's address.
const ALPN: &[u8] = b"itda-code/1";
/// The host's packet towards the viewer that lets the viewer's in through its own firewall.
const KNOCK: &[u8] = b"itda-knock/1";
/// How long a code can be used.
pub const LIFE: Duration = Duration::from_secs(10 * 60);
/// Reaching n0's servers from here.
const ONLINE: Duration = Duration::from_secs(15);
/// Finding the computer that shows the code.
const FIND: Duration = Duration::from_secs(25);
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

/// This side's one endpoint: `run` closes whichever is there at the end.
#[derive(Default)]
struct Held(Mutex<Option<Endpoint>>);

impl Held {
    async fn bind(&self, b: iroh::endpoint::Builder) -> io::Result<Endpoint> {
        let ep = b.bind().await.map_err(other)?;
        *self.0.lock().unwrap() = Some(ep.clone());
        Ok(ep)
    }
    fn take(&self) -> Option<Endpoint> {
        self.0.lock().unwrap().take()
    }
}

/// Names looked up the way everything else on this computer does it. (iroh's own way asks the
/// servers in a settings file that not every computer keeps right, or its maker's choice.)
#[derive(Debug)]
struct ThisComputer;

async fn look_up(host: String) -> Result<Vec<IpAddr>, DnsError> {
    let found = tokio::net::lookup_host((host.trim_end_matches('.'), 0)).await.map_err(n0_error::AnyError::from_std)?;
    Ok(found.map(|a| a.ip()).collect())
}

impl iroh::dns::Resolver for ThisComputer {
    fn lookup_ipv4(&self, host: String) -> Later<BoxIter<Ipv4Addr>> {
        Box::pin(async move {
            let all = look_up(host).await?;
            Ok(Box::new(all.into_iter().filter_map(|a| if let IpAddr::V4(a) = a { Some(a) } else { None })) as BoxIter<_>)
        })
    }
    fn lookup_ipv6(&self, host: String) -> Later<BoxIter<Ipv6Addr>> {
        Box::pin(async move {
            let all = look_up(host).await?;
            Ok(Box::new(all.into_iter().filter_map(|a| if let IpAddr::V6(a) = a { Some(a) } else { None })) as BoxIter<_>)
        })
    }
    /// (Only for an address book kept in DNS, which isn't used.)
    fn lookup_txt(&self, _: String) -> Later<BoxIter<TxtRecordData>> {
        Box::pin(async { Err(n0_error::AnyError::from_std(io::Error::from(io::ErrorKind::Unsupported)).into()) })
    }
    fn clear_cache(&self) {}
    fn reset(&self) -> Box<dyn iroh::dns::Resolver> {
        Box::new(ThisComputer)
    }
}

type Later<T> = std::pin::Pin<Box<dyn Future<Output = Result<T, DnsError>> + Send>>;

/// An endpoint that finds others through n0's servers. A computer that shows a code is written
/// in their address book (`publish`) with the name of its relay, not its addresses. Nothing is
/// asked of the router.
fn through_n0(key: SecretKey, publish: bool) -> iroh::endpoint::Builder {
    use iroh::address_lookup::{PkarrPublisher, PkarrResolver};
    let b = Endpoint::builder(presets::Minimal)
        .secret_key(key)
        .alpns(vec![MEET.to_vec()])
        .relay_mode(iroh::RelayMode::Default)
        .dns_resolver(iroh::dns::DnsResolver::custom(ThisComputer))
        .portmapper_config(iroh::endpoint::PortmapperConfig::Disabled);
    if publish { b.address_lookup(PkarrPublisher::n0_dns()) } else { b.address_lookup(PkarrResolver::n0_dns()) }
}

/// The two have met: close everything that talks to n0, and start again with an endpoint that
/// knows no servers at all. It has the same local ports, which is where the routers and firewalls
/// between the two now let the other side in.
async fn move_out(held: &Held, key: SecretKey) -> io::Result<Endpoint> {
    let old = held.take().ok_or_else(|| other("no endpoint"))?;
    let ports = old.bound_sockets();
    let _ = timeout(Duration::from_secs(3), old.close()).await;
    drop(old);
    let until = tokio::time::Instant::now() + Duration::from_secs(3);
    loop {
        let mut b = Endpoint::builder(presets::Minimal)
            .secret_key(key.clone())
            .alpns(vec![ALPN.to_vec()])
            .relay_mode(iroh::RelayMode::Disabled)
            .dns_resolver(iroh::dns::DnsResolver::custom(ThisComputer))
            .portmapper_config(iroh::endpoint::PortmapperConfig::Disabled)
            .clear_ip_transports();
        for p in &ports {
            b = b.bind_addr(*p).map_err(other)?;
        }
        match held.bind(b).await {
            // (The old sockets may take a moment to go.)
            Err(_) if tokio::time::Instant::now() < until => tokio::time::sleep(Duration::from_millis(20)).await,
            r => return r,
        }
    }
}

/// Run `work` on a thread of its own until it ends or `stop`; the other side is told either way.
fn run<F>(stop: Arc<Stop>, work: impl FnOnce(Arc<Held>) -> F + Send + 'static, done: impl FnOnce(io::Result<()>) + Send + 'static)
where
    F: Future<Output = io::Result<()>>,
{
    std::thread::spawn(move || {
        let rt = match tokio::runtime::Builder::new_current_thread().enable_all().build() {
            Ok(rt) => rt,
            Err(e) => return done(Err(e)),
        };
        let (end, ended) = tokio::sync::oneshot::channel();
        let all = async move {
            let held = Arc::new(Held::default());
            let r = tokio::select! {
                r = work(held.clone()) => r,
                _ = stop.wake.notified() => Ok(()),
            };
            stop.on.store(true, Relaxed);
            let _ = end.send(r);
            if let Some(ep) = held.take() {
                let _ = timeout(Duration::from_secs(3), ep.close()).await;
            }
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

/// Ends when `c` does, or there has been no path to the other side for DIRECT_LOST.
async fn ended(c: &Connection) -> io::Error {
    loop {
        tokio::select! {
            _ = c.closed() => return fail("lost", tr!("code.err.lost")),
            _ = tokio::time::sleep(Duration::from_secs(1)) => {}
        }
        if !direct(c) && !becomes_direct(c, DIRECT_LOST).await {
            c.close(2u32.into(), b"no direct path");
            return fail("lost", tr!("code.err.lost"));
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

/// The first who gets through `hear`. Several are heard at once, so one that stalls doesn't keep
/// the right one out.
async fn first_in<T: Send + 'static, F: Future<Output = Option<T>> + Send + 'static>(ep: &Endpoint, hear: impl Fn(iroh::endpoint::Incoming) -> F) -> io::Result<T> {
    let mut trying = tokio::task::JoinSet::new();
    loop {
        tokio::select! {
            i = ep.accept() => {
                let Some(i) = i else { return Err(fail("lost", tr!("code.err.lost"))) };
                if trying.len() < 16 {
                    trying.spawn(hear(i));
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

/// A connection from the one who typed the code, nobody else.
async fn from_guest(i: iroh::endpoint::Incoming, guest: EndpointId) -> Option<Connection> {
    let c = timeout(HELLO, i).await.ok()?.ok()?;
    if c.remote_id() != guest {
        crate::log!("code: refused a device without the code");
        c.close(1u32.into(), b"");
        return None;
    }
    Some(c)
}

/// Where the viewer is, once each side sees the other directly.
async fn meet_guest(i: iroh::endpoint::Incoming, guest: EndpointId) -> Option<SocketAddr> {
    let c = from_guest(i, guest).await?;
    if !becomes_direct(&c, DIRECT).await {
        crate::log!("code: no direct path to the viewer");
        c.close(2u32.into(), b"no direct path");
        return None;
    }
    let at = peer(&c)?;
    timeout(DIRECT, async {
        let (mut tx, mut rx) = c.accept_bi().await.ok()?;
        rx.read_exact(&mut [0u8; 1]).await.ok()?;
        tx.write_all(&[0]).await.ok()
    })
    .await
    .ok()??;
    let _ = timeout(Duration::from_secs(2), c.closed()).await; // (it has my byte, and moves on)
    Some(at)
}

type Guest = (Connection, SendStream, Hello);

async fn hear_guest(i: iroh::endpoint::Incoming, guest: EndpointId) -> Option<Guest> {
    let c = from_guest(i, guest).await?;
    let hello = timeout(HELLO, async {
        let (tx, mut rx) = c.accept_bi().await.ok()?;
        Some((tx, read_line(&mut rx).await.ok()?))
    });
    let (tx, h) = hello.await.ok()??;
    Some((c, tx, h))
}

#[allow(clippy::too_many_arguments)]
async fn host_on(held: &Held, ep: Endpoint, key: SecretKey, guest: EndpointId, me: Hello, pc: Arc<dyn Computer>, life: Duration, stop: Arc<Stop>, tell: &(dyn Fn(Shown) + Send + Sync)) -> io::Result<()> {
    tell(Shown::Ready);
    let Ok(at) = timeout(life, first_in(&ep, move |i| meet_guest(i, guest))).await else { return Err(fail("code_expired", tr!("code.err.expired"))) };
    let at = at?;
    drop(ep);
    let ep = move_out(held, key).await?;
    let knock = ep.connect(EndpointAddr::new(guest).with_ip_addr(at), KNOCK);
    let came = async {
        tokio::select! {
            r = first_in(&ep, move |i| hear_guest(i, guest)) => r,
            _ = async { let _ = knock.await; std::future::pending::<()>().await } => unreachable!(),
        }
    };
    let Ok(r) = timeout(FIND, came).await else { return Err(fail("lost", tr!("code.err.lost"))) };
    let (c, mut tx, hello) = r?;
    let from = peer(&c).or(Some(at));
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
        e = ended(&c) => {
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
    write_line(&mut tx, &answer).await.map_err(|_| fail("lost", tr!("code.err.lost")))?;
    let _ = tx.finish();
    if !answer.ok {
        let _ = timeout(Duration::from_secs(1), tx.stopped()).await; // (arrived)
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
        _ = ended(&c) => Ok(()), // (the viewer left: the usual end)
        _ = serve => Ok(()),
    }
}

/// Show `code` until it is used, or its time is up. `tell` hears how it goes, `done` the end.
pub fn host(code: Zeroizing<String>, me: Hello, pc: Arc<dyn Computer>, stop: Arc<Stop>, tell: impl Fn(Shown) + Send + Sync + 'static, done: impl FnOnce(io::Result<()>) + Send + 'static) {
    let flag = stop.clone();
    run(stop, move |held| async move {
        let k = keys(&code);
        let ep = held.bind(through_n0(k.host.clone(), true)).await?;
        online(&ep).await?;
        host_on(&held, ep, k.host, k.guest.public(), me, pc, LIFE, flag, &tell).await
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

async fn join_on(held: &Held, ep: Endpoint, key: SecretKey, to: EndpointAddr, me: Hello, tell: &(dyn Fn(Joining) + Send + Sync)) -> io::Result<()> {
    let c = match timeout(FIND, ep.connect(to.clone(), MEET)).await {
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
    let at = peer(&c).ok_or_else(|| fail("code_relay", tr!("code.err.relay")))?;
    // (The other side sees me directly too, or it wouldn't answer.)
    let seen = timeout(DIRECT + Duration::from_secs(2), async {
        let (mut tx, mut rx) = c.open_bi().await.map_err(other)?;
        tx.write_all(&[0]).await.map_err(other)?;
        rx.read_exact(&mut [0u8; 1]).await.map_err(other)
    });
    if !matches!(seen.await, Ok(Ok(()))) {
        return Err(fail("code_relay", tr!("code.err.relay")));
    }
    drop((c, ep));
    let ep = move_out(held, key).await?;
    // (The other side is moving too: a first packet that finds nobody costs a second.)
    tokio::time::sleep(Duration::from_millis(150)).await;
    let Ok(Ok(c)) = timeout(DIRECT, ep.connect(EndpointAddr::new(to.id).with_ip_addr(at), ALPN)).await else {
        return Err(fail("code_relay", tr!("code.err.relay")));
    };
    let (mut tx, mut rx) = c.open_bi().await.map_err(other)?;
    write_line(&mut tx, &me).await?;
    let _ = tx.finish();
    tell(Joining::Asking);
    let answer = timeout(crate::server::ASK_TIME + Duration::from_secs(15), read_line(&mut rx)).await;
    let answer = match answer {
        Ok(Ok(a)) => a,
        Ok(Err(_)) => return Err(fail("lost", tr!("code.err.lost"))),
        Err(_) => return Err(fail("code_declined", tr!("code.err.noAnswer"))),
    };
    if !answer.ok {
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
        e = ended(&c) => Err(e),
        _ = take => Ok(()),
    }
}

/// Open the computer showing `code`. Until `stop`, it answers at `Joined::port` here.
pub fn join(code: Zeroizing<String>, me: Hello, stop: Arc<Stop>, tell: impl Fn(Joining) + Send + Sync + 'static, done: impl FnOnce(io::Result<()>) + Send + 'static) {
    use iroh::Watcher;
    run(stop, move |held| async move {
        let k = keys(&code);
        let ep = held.bind(through_n0(k.guest.clone(), false)).await?;
        // (No waiting for a relay of its own: the other computer's is enough to reach it.)
        let mut relays = ep.home_relay_status();
        match join_on(&held, ep, k.guest, EndpointAddr::from(k.host.public()), me, &tell).await {
            Err(e) if crate::rfb::classify(&e) == "code_none" && !relays.get().iter().any(|r| r.is_connected()) => Err(fail("code_offline", tr!("code.err.offline"))),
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
