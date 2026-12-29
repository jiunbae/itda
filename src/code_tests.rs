//! The two sides over this computer's loopback: no outside servers (no relay, no address book).

use super::*;
use std::io::{Read, Write};
use std::sync::mpsc;
use std::time::Instant;

#[test]
fn a_code_reads_back_however_its_typed() {
    for _ in 0..200 {
        let c = new_code().unwrap();
        assert_eq!(c.len(), LEN);
        let s = shown(&c);
        assert_eq!(s.len(), LEN + 2);
        assert_eq!(typed(&s).unwrap(), c);
        assert_eq!(typed(&s.to_lowercase().replace('0', "o").replace('1', "l").replace('-', " ")).unwrap(), c);
        assert_eq!(typed(&s.replace('1', "I").replace('0', "O").replace('-', "\u{2013}")).unwrap(), c);
    }
    assert_ne!(new_code().unwrap(), new_code().unwrap());
}

#[test]
fn a_mistyped_code_is_told_at_once() {
    let c = new_code().unwrap();
    for i in 0..LEN {
        for a in ALPHABET {
            let mut b = c.as_bytes().to_vec();
            if b[i] == *a {
                continue;
            }
            b[i] = *a;
            assert!(typed(std::str::from_utf8(&b).unwrap()).is_none(), "one wrong character at {i} passed");
        }
    }
    for s in ["", "K7M2", "K7M2-9QXD-4TPA-1", "K7M2-9QXD-4TP!", "\u{ac00}\u{b098}\u{b2e4}", "UUUU-UUUU-UUUU"] {
        assert!(typed(s).is_none(), "{s}");
    }
}

#[test]
fn a_code_makes_the_same_two_keys_everywhere() {
    let (a, b) = (keys("K7M29QXD4TPA"), keys("K7M29QXD4TPA"));
    assert_eq!((a.host.public(), a.guest.public()), (b.host.public(), b.guest.public()));
    assert_ne!(a.host.public(), a.guest.public());
    assert_ne!(a.host.public(), keys("K7M29QXD4TPB").host.public());
}

#[test]
fn a_name_from_the_other_side_is_fit_to_show() {
    let h = |n: &str| Hello::new(n.into(), "beos").plain();
    assert_eq!(h("Mac\n\u{202e}\u{1b}[31m mini ").name, "Mac[31m mini");
    assert_eq!(h(&"\u{ac00}".repeat(100)).name.chars().count(), 40);
    assert_eq!(h("").os, "");
}

const HI: &[u8] = b"RFB 003.008\n";

/// The other computer's screen, once it has said hello.
fn screen_at(port: u16) -> std::net::TcpStream {
    let mut s = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
    s.set_read_timeout(Some(SOON)).unwrap();
    let mut hi = [0; HI.len()];
    s.read_exact(&mut hi).expect("the screen didn't speak first");
    assert_eq!(hi, HI);
    s
}

/// A stand-in for the shared computer: speaks first, as a VNC server does, then echoes; and
/// remembers what was asked.
struct Echo {
    allow: bool,
    ready: bool,
    asked: Mutex<Vec<String>>,
    pass: Mutex<Vec<String>>,
}

impl Computer for Echo {
    fn allow(&self, who: &str, from: Option<IpAddr>, over: Box<dyn Fn() -> bool + Send>) -> bool {
        self.asked.lock().unwrap().push(who.into());
        assert!(from.is_some() && !over());
        self.allow
    }
    fn screen(&self, _: Option<SocketAddr>, pass: &str) -> io::Result<std::net::TcpStream> {
        self.pass.lock().unwrap().push(pass.into());
        let l = std::net::TcpListener::bind("127.0.0.1:0")?;
        let near = std::net::TcpStream::connect(l.local_addr()?)?;
        let (mut far, _) = l.accept()?;
        std::thread::spawn(move || {
            let mut to = far.try_clone().unwrap();
            let _ = to.write_all(HI);
            let _ = io::copy(&mut far, &mut to);
        });
        Ok(near)
    }
    fn ready(&self) -> io::Result<()> {
        if self.ready { Ok(()) } else { Err(other("no permission")) }
    }
}

fn here(key: SecretKey) -> iroh::endpoint::Builder {
    Endpoint::builder(presets::Minimal)
        .secret_key(key)
        .alpns(vec![ALPN.to_vec()])
        .relay_mode(iroh::RelayMode::Disabled)
        .clear_ip_transports()
        .bind_addr("127.0.0.1:0")
        .unwrap()
}

type Ended = mpsc::Receiver<io::Result<()>>;

/// The computer showing `code`: where it is, what it says, and how it ends.
fn show(code: &str, pc: Arc<dyn Computer>, life: Duration, stop: Arc<Stop>) -> (EndpointAddr, mpsc::Receiver<Shown>, Ended) {
    let code = code.to_string();
    let ((at, at2), (tell, told), (done, ended)) = (mpsc::channel(), mpsc::channel(), mpsc::channel());
    let flag = stop.clone();
    let make = move || {
        let k = keys(&code);
        Ok((here(k.host), k.guest.public(), Gate::default()))
    };
    run(stop, make, move |ep, guest, gate| async move {
        let ip = ep.bound_sockets()[0];
        at.send(EndpointAddr::new(ep.id()).with_ip_addr(ip)).unwrap();
        host_on(&ep, gate, guest, Hello::new("Studio".into(), "mac"), pc, life, flag, &move |s| { let _ = tell.send(s); }).await
    }, move |r| { let _ = done.send(r); });
    (at2.recv_timeout(Duration::from_secs(10)).unwrap(), told, ended)
}

fn type_in(key: SecretKey, to: EndpointAddr, stop: Arc<Stop>) -> (mpsc::Receiver<Joining>, Ended) {
    let ((tell, told), (done, ended)) = (mpsc::channel(), mpsc::channel());
    let host = to.id;
    run(stop, move || Ok((here(key), host, Gate::default())), move |ep, _, gate| async move {
        join_on(&ep, gate, to, Hello::new("Laptop".into(), "windows"), &move |s| { let _ = tell.send(s); }).await
    }, move |r| { let _ = done.send(r); });
    (told, ended)
}

fn echo(allow: bool, ready: bool) -> Arc<Echo> {
    Arc::new(Echo { allow, ready, asked: Mutex::default(), pass: Mutex::default() })
}

const SOON: Duration = Duration::from_secs(20);

fn class(e: Result<io::Result<()>, mpsc::RecvTimeoutError>) -> &'static str {
    crate::rfb::classify(&e.expect("still going").expect_err("no error"))
}

fn joined(told: &mpsc::Receiver<Joining>) -> Joined {
    assert!(matches!(told.recv_timeout(SOON), Ok(Joining::Asking)));
    match told.recv_timeout(SOON) {
        Ok(Joining::Open(j)) => j,
        r => panic!("not open: {r:?}"),
    }
}

#[test]
fn the_code_opens_the_screen_until_the_viewer_leaves() {
    let (pc, code) = (echo(true, true), "K7M29QXD4TPA");
    let (at, shown, host_end) = show(code, pc.clone(), LIFE, Arc::default());
    let stop = Arc::new(Stop::default());
    let (told, _end) = type_in(keys(code).guest, at, stop.clone());
    let j = joined(&told);
    assert_eq!((j.name.as_str(), j.os.as_str(), j.pass.len()), ("Studio", "mac", 8));
    assert_eq!([(); 3].map(|_| shown.recv_timeout(SOON).unwrap()), [Shown::Ready, Shown::Asking("Laptop".into()), Shown::Live("Laptop".into())]);
    assert_eq!(*pc.asked.lock().unwrap(), ["Laptop"]);
    // Two connections at once (a window per display), each with its own bytes, more than fits
    // in one read.
    let one = |seed: u8| {
        let mut s = screen_at(j.port);
        let data: Vec<u8> = (0..3_000_000u32).map(|i| (i.wrapping_mul(31) >> 3) as u8 ^ seed).collect();
        let (mut w, d2) = (s.try_clone().unwrap(), data.clone());
        let t = std::thread::spawn(move || w.write_all(&d2).unwrap());
        let mut back = vec![0; data.len()];
        s.read_exact(&mut back).unwrap();
        t.join().unwrap();
        assert!(back == data);
    };
    std::thread::scope(|t| {
        t.spawn(|| one(1));
        t.spawn(|| one(2));
    });
    assert!(pc.pass.lock().unwrap().iter().all(|p| *p == j.pass));
    stop.stop();
    assert!(host_end.recv_timeout(SOON).unwrap().is_ok(), "the viewer leaving is the usual end");
    // Neither the code nor the port here works after that.
    std::thread::sleep(Duration::from_millis(200));
    assert!(std::net::TcpStream::connect(("127.0.0.1", j.port)).is_err());
}

#[test]
fn someone_without_the_code_never_reaches_the_person() {
    let (pc, code) = (echo(true, true), "K7M29QXD4TPA");
    let (at, shown, _end) = show(code, pc.clone(), LIFE, Arc::default());
    // They know the address and the public key, as n0 does.
    let (_told, end) = type_in(SecretKey::from_bytes(&[7; 32]), at.clone(), Arc::default());
    assert!(end.recv_timeout(SOON).unwrap().is_err());
    assert!(pc.asked.lock().unwrap().is_empty() && pc.pass.lock().unwrap().is_empty());
    // The code still works for the right one.
    let (told, _end2) = type_in(keys(code).guest, at, Arc::default());
    joined(&told);
    assert_eq!(shown.recv_timeout(SOON).unwrap(), Shown::Ready);
}

#[test]
fn a_no_ends_the_code_and_shows_nothing() {
    for (allow, ready, why) in [(false, true, "code_declined"), (true, false, "code_screen")] {
        let (pc, code) = (echo(allow, ready), "K7M29QXD4TPA");
        let (at, _shown, host_end) = show(code, pc.clone(), LIFE, Arc::default());
        let (told, end) = type_in(keys(code).guest, at.clone(), Arc::default());
        assert!(matches!(told.recv_timeout(SOON), Ok(Joining::Asking)));
        assert_eq!(class(end.recv_timeout(SOON)), why);
        assert!(host_end.recv_timeout(SOON).unwrap().is_err());
        assert!(pc.pass.lock().unwrap().is_empty(), "a screen was opened");
    }
}

#[test]
fn an_unused_code_runs_out_and_a_cancelled_one_stops() {
    let (_at, _s, end) = show("K7M29QXD4TPA", echo(true, true), Duration::from_millis(300), Arc::default());
    assert_eq!(class(end.recv_timeout(SOON)), "code_expired");
    let stop = Arc::new(Stop::default());
    let (_at, _s, end) = show("K7M29QXD4TPA", echo(true, true), LIFE, stop.clone());
    let t = Instant::now();
    stop.stop();
    assert!(end.recv_timeout(SOON).unwrap().is_ok() && t.elapsed() < Duration::from_secs(5));
}

#[test]
fn the_computer_ending_it_ends_the_viewer_too() {
    let (code, stop) = ("K7M29QXD4TPA", Arc::new(Stop::default()));
    let (at, _shown, _host_end) = show(code, echo(true, true), LIFE, stop.clone());
    let (told, end) = type_in(keys(code).guest, at, Arc::default());
    joined(&told);
    stop.stop();
    assert_eq!(class(end.recv_timeout(SOON)), "lost");
}

/// Whoever cancels while the person is being asked, the other side knows at once.
#[test]
fn leaving_while_asked_is_told_at_once() {
    struct Slow(mpsc::Sender<Duration>);
    impl Computer for Slow {
        fn allow(&self, _: &str, _: Option<IpAddr>, over: Box<dyn Fn() -> bool + Send>) -> bool {
            let t = Instant::now();
            while !over() && t.elapsed() < SOON {
                std::thread::sleep(Duration::from_millis(10));
            }
            let _ = self.0.send(t.elapsed());
            false
        }
        fn screen(&self, _: Option<SocketAddr>, _: &str) -> io::Result<std::net::TcpStream> {
            panic!("shown")
        }
        fn ready(&self) -> io::Result<()> {
            Ok(())
        }
    }
    for host_leaves in [false, true] {
        let ((asked, gone), code) = (mpsc::channel(), "K7M29QXD4TPA");
        let (host, guest) = (Arc::new(Stop::default()), Arc::new(Stop::default()));
        let (at, shown, host_end) = show(code, Arc::new(Slow(asked)), LIFE, host.clone());
        let (_told, guest_end) = type_in(keys(code).guest, at, guest.clone());
        while !matches!(shown.recv_timeout(SOON).unwrap(), Shown::Asking(_)) {}
        std::thread::sleep(Duration::from_millis(300));
        let t = Instant::now();
        if host_leaves {
            host.stop();
            assert_eq!(class(guest_end.recv_timeout(SOON)), "lost");
        } else {
            guest.stop();
            assert_eq!(class(host_end.recv_timeout(SOON)), "lost");
        }
        assert!(t.elapsed() < Duration::from_secs(2), "{:?}", t.elapsed());
        assert!(gone.recv_timeout(SOON).unwrap() < Duration::from_secs(4), "the question stayed");
    }
}

#[test]
fn only_the_newest_code_is_listened_to() {
    let s = Slot::new();
    let (a, stop_a) = s.begin();
    assert!(s.is(a) && !stop_a.stopped());
    let (b, stop_b) = s.begin();
    assert!(!s.is(a) && s.is(b) && stop_a.stopped() && !stop_b.stopped());
    s.end();
    assert!(!s.is(b) && stop_b.stopped());
}

#[test]
fn the_gate_only_leads_to_n0_and_nowhere_once_shut() {
    let ok = |s: &str| Gate::allowed(format!("{s}\r\nHost: x\r\n\r\n").as_bytes());
    assert_eq!(ok("CONNECT usw1-1.relay.n0.iroh.link.:443 HTTP/1.1").as_deref(), Some("usw1-1.relay.n0.iroh.link"));
    assert_eq!(ok("CONNECT dns.iroh.link:443 HTTP/1.1").as_deref(), Some("dns.iroh.link"));
    for s in ["CONNECT example.com:443 HTTP/1.1", "CONNECT dns.iroh.link:22 HTTP/1.1", "CONNECT eviliroh.link:443 HTTP/1.1", "CONNECT 127.0.0.1:443 HTTP/1.1", "GET http://dns.iroh.link/ HTTP/1.1", "CONNECT a@b.iroh.link:443 HTTP/1.1"] {
        assert_eq!(ok(s), None, "{s}");
    }
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
    rt.block_on(async {
        let (mut gate, at) = Gate::new().unwrap();
        gate.open().unwrap();
        // One held open (its request unfinished), as a relay connection would be.
        let mut held = tokio::net::TcpStream::connect(at).await.unwrap();
        held.write_all(b"CONNECT ").await.unwrap();
        let mut s = tokio::net::TcpStream::connect(at).await.unwrap();
        s.write_all(b"CONNECT example.com:443 HTTP/1.1\r\n\r\n").await.unwrap();
        let mut b = [0; 12];
        s.read_exact(&mut b).await.unwrap();
        assert_eq!(&b, b"HTTP/1.1 403");
        gate.shut.cancel();
        let end = timeout(Duration::from_secs(5), held.read(&mut b)).await.expect("still open");
        assert!(matches!(end, Ok(0) | Err(_)));
        // Still taken, by nobody who answers.
        let mut s = tokio::net::TcpStream::connect(at).await.unwrap();
        let _ = s.write_all(b"CONNECT dns.iroh.link:443 HTTP/1.1\r\n\r\n").await;
        let end = timeout(Duration::from_secs(5), s.read(&mut b)).await.expect("let through");
        assert!(matches!(end, Ok(0) | Err(_)));
        assert!(tokio::net::TcpListener::bind(at).await.is_err());
    });
}

/// Through n0's real servers, with this computer on both sides and a made-up screen:
/// `cargo test code::tests::real -- --ignored --nocapture`. Also checks what their address book
/// is told (nothing but a relay's name).
#[test]
#[ignore = "uses n0's public servers"]
fn real_servers() {
    let (pc, code) = (echo(true, true), new_code().unwrap());
    let ((tell, shown), (done, host_end)) = (mpsc::channel(), mpsc::channel());
    let t = Instant::now();
    host(code.clone(), Hello::new("Studio".into(), "mac"), pc.clone(), Arc::default(), move |s| { let _ = tell.send(s); }, move |r| { let _ = done.send(r); });
    assert_eq!(shown.recv_timeout(Duration::from_secs(30)).unwrap(), Shown::Ready);
    println!("code ready after {:.1?}", t.elapsed());
    std::thread::sleep(Duration::from_secs(2)); // (as long as anyone takes to type it)
    let record = std::process::Command::new("curl").args(["-sS", "-m", "10", "--output", "-"]).arg(format!("https://dns.iroh.link/pkarr/{}", keys(&code).host.public().to_z32())).output().unwrap().stdout;
    let text: String = record.iter().skip(72).map(|&b| if (32..127).contains(&b) { b as char } else { '.' }).collect();
    println!("n0's address book ({} bytes): {text}", record.len());
    assert!(text.contains("relay=https://") && !text.contains("addr="), "more than the relay was published");
    let ((tell, told), (done, _end)) = (mpsc::channel(), mpsc::channel());
    let (t, stop) = (Instant::now(), Arc::new(Stop::default()));
    join(code, Hello::new("Laptop".into(), "windows"), stop.clone(), move |s| { let _ = tell.send(s); }, move |r| { let _ = done.send(r); });
    let j = joined(&told);
    println!("open after {:.1?}", t.elapsed());
    let mut s = screen_at(j.port);
    let mut b = [0; 1];
    let mut times: Vec<_> = (0..200).map(|_| { let t = Instant::now(); s.write_all(&[1]).unwrap(); s.read_exact(&mut b).unwrap(); t.elapsed() }).collect();
    times.sort();
    println!("round trip: middle {:.1?}, worst {:.1?}", times[100], times[199]);
    // Longer than a path without a word lasts (15 s): the direct one stands on its own, and
    // nothing here is connected to anything outside any more.
    std::thread::sleep(Duration::from_secs(20));
    s.write_all(&[1]).unwrap();
    s.read_exact(&mut b).unwrap();
    let web = std::process::Command::new("/usr/sbin/lsof").args(["-nP", "-a", "-iTCP", "-p", &std::process::id().to_string()]).output().unwrap().stdout;
    let web = String::from_utf8_lossy(&web);
    let out: Vec<_> = web.lines().filter(|l| l.contains(":443")).collect();
    println!("connections to a web server 20 s later: {out:?}");
    assert!(out.is_empty());
    let t = Instant::now();
    stop.stop();
    assert!(host_end.recv_timeout(SOON).unwrap().is_ok());
    println!("the other side knew it ended after {:.1?}", t.elapsed());
    assert!(t.elapsed() < Duration::from_secs(1));
}
