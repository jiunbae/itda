//! Reconnect boundary vs. held keys/buttons and pointer coordinates, through the product's
//! own ui::mouse / ui::key / ui::release_all and the real net::spawn reconnect loop, against a
//! synthetic RFB server on 127.0.0.1 (no real host, display, desktop input or account).
//! Each test owns the process-wide net::Shared: run one per process (`--exact`, --ignored).
use super::*;
use crate::rfb::{self, Creds};
use std::io::{Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use std::sync::atomic::Ordering::SeqCst;
use windows_sys::Win32::UI::WindowsAndMessaging::{CreateWindowExW, DefWindowProcW, RegisterClassW, SetWindowPos, WNDCLASSW, WS_POPUP, SWP_NOMOVE, SWP_NOZORDER};

#[derive(Debug, Clone, PartialEq)]
enum Msg {
    Key(bool, u32),
    Ptr(u8, u16, u16),
    Other(u8),
}

/// One synthetic connection's client messages (after the handshake's own setup packet).
type Log = Arc<Mutex<Vec<Msg>>>;

struct Server {
    addr: String,
    logs: Arc<Mutex<Vec<Log>>>,
    socks: Arc<Mutex<Vec<TcpStream>>>,
    /// Connection n >= 1 waits for a size here before it answers the handshake.
    gate: Sender<(u16, u16)>,
}

fn rd(s: &mut TcpStream, n: usize) -> std::io::Result<Vec<u8>> {
    let mut b = vec![0u8; n];
    s.read_exact(&mut b)?;
    Ok(b)
}

fn serve(mut s: TcpStream, w: u16, h: u16, log: Log) -> std::io::Result<()> {
    s.write_all(b"RFB 003.008\n")?;
    rd(&mut s, 12)?;
    s.write_all(&[1, 1])?; // one security type: None
    rd(&mut s, 1)?;
    s.write_all(&0u32.to_be_bytes())?; // SecurityResult OK
    rd(&mut s, 1)?; // ClientInit
    let mut init = Vec::new();
    init.extend_from_slice(&w.to_be_bytes());
    init.extend_from_slice(&h.to_be_bytes());
    init.extend_from_slice(&[32, 24, 0, 1, 0, 255, 0, 255, 0, 255, 16, 8, 0, 0, 0, 0]);
    init.extend_from_slice(&4u32.to_be_bytes());
    init.extend_from_slice(b"synt");
    s.write_all(&init)?;
    loop {
        let t = rd(&mut s, 1)?[0];
        match t {
            0 => { rd(&mut s, 19)?; log.lock().unwrap().push(Msg::Other(0)); }
            2 => {
                let b = rd(&mut s, 3)?;
                let n = u16::from_be_bytes([b[1], b[2]]) as usize;
                rd(&mut s, 4 * n)?;
                log.lock().unwrap().push(Msg::Other(2));
            }
            3 => {
                let b = rd(&mut s, 9)?;
                // Answer full (non-incremental) requests, which include the liveness probe,
                // with an empty update; incremental ones stay unanswered (a still screen).
                if b[0] == 0 {
                    s.write_all(&[0, 0, 0, 0])?;
                }
            }
            4 => {
                let b = rd(&mut s, 7)?;
                log.lock().unwrap().push(Msg::Key(b[0] != 0, u32::from_be_bytes([b[3], b[4], b[5], b[6]])));
            }
            5 => {
                let b = rd(&mut s, 5)?;
                log.lock().unwrap().push(Msg::Ptr(b[0], u16::from_be_bytes([b[1], b[2]]), u16::from_be_bytes([b[3], b[4]])));
            }
            6 => {
                let b = rd(&mut s, 7)?;
                let n = i32::from_be_bytes([b[3], b[4], b[5], b[6]]).unsigned_abs() as usize;
                rd(&mut s, n)?;
                log.lock().unwrap().push(Msg::Other(6));
            }
            251 => {
                let b = rd(&mut s, 7)?;
                rd(&mut s, 16 * b[5] as usize)?;
                log.lock().unwrap().push(Msg::Other(251));
            }
            other => panic!("unexpected client message {other}"),
        }
    }
}

fn server(first: (u16, u16)) -> Server {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = l.local_addr().unwrap().to_string();
    let logs: Arc<Mutex<Vec<Log>>> = Arc::default();
    let socks: Arc<Mutex<Vec<TcpStream>>> = Arc::default();
    let (gate, rx): (Sender<(u16, u16)>, Receiver<(u16, u16)>) = channel();
    let (logs2, socks2) = (logs.clone(), socks.clone());
    std::thread::spawn(move || {
        for (n, s) in l.incoming().enumerate() {
            let s = s.unwrap();
            let (w, h) = if n == 0 { first } else { rx.recv().unwrap() };
            let log: Log = Arc::default();
            logs2.lock().unwrap().push(log.clone());
            socks2.lock().unwrap().push(s.try_clone().unwrap());
            std::thread::spawn(move || { let _ = serve(s, w, h, log); });
        }
    });
    Server { addr, logs, socks, gate }
}

impl Server {
    fn log(&self, n: usize) -> Vec<Msg> {
        self.logs.lock().unwrap().get(n).map(|l| l.lock().unwrap().clone()).unwrap_or_default()
    }
    fn drop_conn(&self, n: usize) {
        let _ = self.socks.lock().unwrap()[n].shutdown(Shutdown::Both);
    }
}

fn wait(what: &str, secs: u64, f: impl Fn() -> bool) {
    let end = Instant::now() + Duration::from_secs(secs);
    while !f() {
        assert!(Instant::now() < end, "timed out waiting: {what}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn disconnected() -> bool {
    !sh().status.lock().unwrap().is_empty()
}

/// A real (hidden, popup) window of this thread, client area w x h: the product maps mouse
/// coordinates through GetClientRect of the window the message came to.
unsafe fn window(w: i32, h: i32) -> HWND {
    let cls = wide("itda_reconnect_test");
    let wc = WNDCLASSW { lpfnWndProc: Some(DefWindowProcW), hInstance: GetModuleHandleW(null()), lpszClassName: cls.as_ptr(), ..std::mem::zeroed() };
    RegisterClassW(&wc);
    let h = CreateWindowExW(0, cls.as_ptr(), cls.as_ptr(), WS_POPUP, 0, 0, w, h, null_mut(), null_mut(), wc.hInstance, null());
    assert!(!h.is_null(), "CreateWindowExW failed");
    h
}

fn mlp(x: i32, y: i32) -> LPARAM {
    ((x & 0xffff) | ((y & 0xffff) << 16)) as LPARAM
}

/// lParam of a WM_KEYDOWN/UP for scan code `scan` (bit 30: was already down = auto-repeat;
/// bit 31: transition up).
fn klp(scan: u32, repeat: bool, up: bool) -> LPARAM {
    (1 | (scan << 16) | ((repeat as u32) << 30) | ((up as u32) << 31)) as LPARAM
}

const VK_A: WPARAM = 0x41;
const SCAN_A: u32 = 0x1e;

/// Connect A (1280x720) through the product's own rfb::connect, start the product's network
/// thread, and open a 1280x720 window.
unsafe fn start() -> (Server, HWND) {
    let srv = server((1280, 720));
    let creds = Creds { user: String::new(), pass: String::new() };
    let sess = rfb::connect(&srv.addr, &creds).expect("connect A");
    net::init(sess.writer, sess.width, sess.height).unwrap();
    sh().auto_reconnect.store(true, Relaxed);
    let addr = srv.addr.clone();
    let dial: net::Dial = Arc::new(move || Ok(addr.clone()));
    net::spawn(sess.reader, dial, creds);
    let h = window(1280, 720);
    (srv, h)
}

fn keys_on(log: &[Msg]) -> Vec<(bool, u32)> {
    log.iter().filter_map(|m| if let Msg::Key(d, s) = m { Some((*d, *s)) } else { None }).collect()
}
fn ptrs_on(log: &[Msg]) -> Vec<(u8, u16, u16)> {
    log.iter().filter_map(|m| if let Msg::Ptr(b, x, y) = m { Some((*b, *x, *y)) } else { None }).collect()
}

/// Press on A, lose the link, let go while it reconnects, reconnect to B at another size,
/// then move the mouse: B must see no key at all and no button held.
#[test]
#[ignore]
fn released_while_reconnecting() {
    unsafe {
        let (srv, h) = start();
        mouse(h, WM_LBUTTONDOWN, mlp(100, 100));
        key(h, WM_KEYDOWN, VK_A, klp(SCAN_A, false, false));
        wait("A got the press", 3, || keys_on(&srv.log(0)).len() == 1 && ptrs_on(&srv.log(0)).len() == 1);
        let a = srv.log(0);
        println!("A: {a:?}");
        let sym = keys_on(&a).first().map(|k| k.1).expect("A saw a key");
        assert_eq!(ptrs_on(&a), [(1, 100, 100)], "A: left down at (100,100)");
        srv.drop_conn(0);
        wait("reconnecting", 3, disconnected);
        mouse(h, WM_LBUTTONUP, mlp(110, 110));
        key(h, WM_KEYUP, VK_A, klp(SCAN_A, true, true));
        println!("after release while reconnecting: buttons={} keys={:?}", ui(|u| u.buttons), ui(|u| u.keys.clone()));
        srv.gate.send((800, 600)).unwrap();
        wait("reconnected to B", 5, || !disconnected() && sh().size() == (800, 600));
        mouse(h, WM_MOUSEMOVE, mlp(640, 360));
        std::thread::sleep(Duration::from_millis(300));
        let b = srv.log(1);
        println!("B: {b:?} (sym {sym:#x})");
        assert_eq!(keys_on(&b), [], "B: no key event for a key it never saw");
        assert_eq!(ptrs_on(&b), [(0, 400, 300)], "B: no button held; (640,360) in 1280x720 over 800x600 -> (400,300)");
        assert_eq!(ui(|u| u.buttons), 0, "UI still thinks a button is down");
    }
}

/// Press on A and keep holding across the reconnect; auto-repeat once on B, then let go on B.
/// B may see the repeat as a press, but never a release without its press.
#[test]
#[ignore]
fn held_across_reconnect() {
    unsafe {
        let (srv, h) = start();
        mouse(h, WM_LBUTTONDOWN, mlp(100, 100));
        key(h, WM_KEYDOWN, VK_A, klp(SCAN_A, false, false));
        wait("A got the press", 3, || keys_on(&srv.log(0)).len() == 1 && ptrs_on(&srv.log(0)).len() == 1);
        srv.drop_conn(0);
        wait("reconnecting", 3, disconnected);
        srv.gate.send((800, 600)).unwrap();
        wait("reconnected to B", 5, || !disconnected() && sh().size() == (800, 600));
        // Physical key still held: Windows auto-repeats; then the key comes up.
        key(h, WM_KEYDOWN, VK_A, klp(SCAN_A, true, false));
        key(h, WM_KEYUP, VK_A, klp(SCAN_A, true, true));
        // Then a fresh key that starts and ends on B, and the button comes up.
        mouse(h, WM_LBUTTONUP, mlp(640, 360));
        std::thread::sleep(Duration::from_millis(300));
        let b = srv.log(1);
        println!("B: {b:?}");
        let mut down = std::collections::HashSet::new();
        for (d, s) in keys_on(&b) {
            if d {
                down.insert(s);
            } else {
                assert!(down.remove(&s), "B: release of {s:#x} without a press on B");
            }
        }
        assert!(down.is_empty(), "B: left held {down:?}");
        assert_eq!(ui(|u| u.keys.len()), 0);
    }
}

/// A key and a button still held on A when the link drops, never let go before B: B must not
/// get a release for them either from focus loss (release_all).
#[test]
#[ignore]
fn focus_lost_after_reconnect() {
    unsafe {
        let (srv, h) = start();
        mouse(h, WM_LBUTTONDOWN, mlp(1200, 700));
        key(h, WM_KEYDOWN, VK_A, klp(SCAN_A, false, false));
        wait("A got the press", 3, || keys_on(&srv.log(0)).len() == 1 && ptrs_on(&srv.log(0)).len() == 1);
        srv.drop_conn(0);
        wait("reconnecting", 3, disconnected);
        srv.gate.send((800, 600)).unwrap();
        wait("reconnected to B", 5, || !disconnected() && sh().size() == (800, 600));
        release_all();
        std::thread::sleep(Duration::from_millis(300));
        let b = srv.log(1);
        println!("B: {b:?}");
        assert_eq!(keys_on(&b), [], "B: release_all sent a key release B never pressed");
        for (_, x, y) in ptrs_on(&b) {
            assert!(x < 800 && y < 600, "B: pointer ({x},{y}) outside its 800x600 screen");
        }
    }
}

/// Coordinates after the server's size changes and after the window is resized.
#[test]
#[ignore]
fn coordinates_follow_sizes() {
    unsafe {
        let (srv, h) = start();
        mouse(h, WM_MOUSEMOVE, mlp(1279, 719));
        mouse(h, WM_MOUSEMOVE, mlp(640, 360));
        wait("A got moves", 3, || ptrs_on(&srv.log(0)).len() >= 2);
        assert_eq!(ptrs_on(&srv.log(0)), [(0, 1279, 719), (0, 640, 360)], "A 1:1");
        srv.drop_conn(0);
        wait("reconnecting", 3, disconnected);
        srv.gate.send((800, 600)).unwrap();
        wait("reconnected to B", 5, || !disconnected() && sh().size() == (800, 600));
        // 1280x720 client over 800x600: scale 1.2, 960 wide, 160 left margin.
        for (x, y) in [(640, 360), (160, 0), (1119, 719), (0, 0), (1279, 719)] {
            mouse(h, WM_MOUSEMOVE, mlp(x, y));
        }
        SetWindowPos(h, null_mut(), 0, 0, 1600, 900, SWP_NOMOVE | SWP_NOZORDER);
        // 1600x900 over 800x600: scale 1.5, 1200 wide, 200 left margin.
        for (x, y) in [(800, 450), (200, 0), (1399, 899)] {
            mouse(h, WM_MOUSEMOVE, mlp(x, y));
        }
        std::thread::sleep(Duration::from_millis(300));
        let b = ptrs_on(&srv.log(1));
        println!("B: {b:?}");
        assert_eq!(b, [(0, 400, 300), (0, 0, 0), (0, 799, 599), (0, 0, 0), (0, 799, 599), (0, 400, 300), (0, 0, 0), (0, 799, 599)]);
    }
}

/// Held on A across the reconnect and let go on B with no auto-repeat in between: B must not
/// get the release of a key it never saw pressed.
#[test]
#[ignore]
fn released_after_reconnect_no_repeat() {
    unsafe {
        let (srv, h) = start();
        key(h, WM_KEYDOWN, VK_A, klp(SCAN_A, false, false));
        wait("A got the press", 3, || keys_on(&srv.log(0)).len() == 1);
        srv.drop_conn(0);
        wait("reconnecting", 3, disconnected);
        srv.gate.send((800, 600)).unwrap();
        wait("reconnected to B", 5, || !disconnected() && sh().size() == (800, 600));
        key(h, WM_KEYUP, VK_A, klp(SCAN_A, true, true));
        std::thread::sleep(Duration::from_millis(300));
        let b = srv.log(1);
        println!("B: {b:?}");
        assert_eq!(keys_on(&b), [], "B: release of a key pressed only on A");
        assert_eq!(ui(|u| u.keys.len()), 0);
    }
}

// ---------------------------------------------------------------- v2: switch race, P2/P3

/// Test-only sync point: product code that reads the connection a send goes to calls this
/// right after the read and before the socket write (one shot).
pub(crate) static TAG_HOOK: Mutex<Option<Box<dyn FnMut() + Send>>> = Mutex::new(None);
pub(crate) fn tag_read() {
    let f = TAG_HOOK.lock().unwrap().take();
    if let Some(mut f) = f {
        f();
    }
}

/// T1: the link switches to B between the UI reading the connection and writing the press.
/// What B gets must be the press and its release, or neither.
#[test]
#[ignore]
fn switch_race_key() {
    unsafe {
        let (srv, h) = start();
        srv.drop_conn(0);
        wait("reconnecting", 3, disconnected);
        let gate = srv.gate.clone();
        *TAG_HOOK.lock().unwrap() = Some(Box::new(move || {
            gate.send((800, 600)).unwrap();
            let end = Instant::now() + Duration::from_millis(1500);
            while disconnected() && Instant::now() < end {
                std::thread::sleep(Duration::from_millis(5));
            }
            println!("hook: switched to B before the write = {}", !disconnected());
        }));
        key(h, WM_KEYDOWN, VK_A, klp(SCAN_A, false, false));
        let left = TAG_HOOK.lock().unwrap().take();
        if let Some(mut f) = left {
            println!("no tag point in this build: switching after the press");
            f();
        }
        wait("reconnected to B", 5, || !disconnected() && sh().size() == (800, 600));
        key(h, WM_KEYUP, VK_A, klp(SCAN_A, true, true));
        std::thread::sleep(Duration::from_millis(300));
        let b = srv.log(1);
        println!("A: {:?}\nB: {b:?}", srv.log(0));
        let k = keys_on(&b);
        let downs = k.iter().filter(|x| x.0).count();
        let ups = k.iter().filter(|x| !x.0).count();
        assert_eq!(downs, ups, "B: press/release must be both or neither: {k:?}");
        assert_eq!(ui(|u| u.keys.len()), 0);
    }
}

/// T2: a button pressed on A and still held: after the switch to a smaller B, a wheel at the
/// old position, a move and another wheel come before the button is let go.
#[test]
#[ignore]
fn held_button_move_wheel_shrink() {
    unsafe {
        let (srv, h) = start();
        mouse(h, WM_LBUTTONDOWN, mlp(1200, 700));
        wait("A got the press", 3, || ptrs_on(&srv.log(0)).len() == 1);
        srv.drop_conn(0);
        wait("reconnecting", 3, disconnected);
        srv.gate.send((800, 600)).unwrap();
        wait("reconnected to B", 5, || !disconnected() && sh().size() == (800, 600));
        wheel(false, 120);
        mouse(h, WM_MOUSEMOVE, mlp(640, 360));
        wheel(false, 120);
        mouse(h, WM_LBUTTONUP, mlp(640, 360));
        std::thread::sleep(Duration::from_millis(300));
        let b = ptrs_on(&srv.log(1));
        println!("B: {b:?}");
        let outside: Vec<_> = b.iter().filter(|p| p.1 >= 800 || p.2 >= 600).collect();
        let held: Vec<_> = b.iter().filter(|p| p.0 & 1 != 0).collect();
        println!("P3 outside 800x600: {outside:?}\nP2 A's left button on B: {held:?}");
        assert!(outside.is_empty() && held.is_empty(), "P3 outside={outside:?} P2 held={held:?}");
    }
}

/// Same connection: drag, wheel during drag, double click, auto-repeat and capture unchanged.
#[test]
#[ignore]
fn same_conn_preserved() {
    unsafe {
        let (srv, h) = start();
        mouse(h, WM_LBUTTONDOWN, mlp(100, 100));
        let captured = windows_sys::Win32::UI::Input::KeyboardAndMouse::GetCapture() == h;
        mouse(h, WM_MOUSEMOVE, mlp(200, 200));
        wheel(false, 120);
        mouse(h, WM_LBUTTONUP, mlp(200, 200));
        let released = windows_sys::Win32::UI::Input::KeyboardAndMouse::GetCapture().is_null();
        for m in [WM_LBUTTONDOWN, WM_LBUTTONUP, WM_LBUTTONDOWN, WM_LBUTTONUP] {
            mouse(h, m, mlp(300, 300));
        }
        key(h, WM_KEYDOWN, VK_A, klp(SCAN_A, false, false));
        key(h, WM_KEYDOWN, VK_A, klp(SCAN_A, true, false));
        key(h, WM_KEYUP, VK_A, klp(SCAN_A, true, true));
        std::thread::sleep(Duration::from_millis(300));
        let a = srv.log(0);
        println!("A: {a:?} captured={captured} released={released}");
        assert!(captured && released, "capture");
        assert_eq!(ptrs_on(&a), [(1, 100, 100), (1, 200, 200), (9, 200, 200), (1, 200, 200), (0, 200, 200), (1, 300, 300), (0, 300, 300), (1, 300, 300), (0, 300, 300)]);
        assert_eq!(keys_on(&a), [(true, 0x61), (true, 0x61), (false, 0x61)]);
    }
}

// ---------------------------------------------------------------- v3: strict switch, sizes, combos

/// Test-only sync point on the network thread, just before the reconnect takes `out` to switch
/// writers (one shot).
pub(crate) static SWAP_HOOK: Mutex<Option<Box<dyn FnMut() + Send>>> = Mutex::new(None);
pub(crate) fn swap_point() {
    let f = SWAP_HOOK.lock().unwrap().take();
    if let Some(mut f) = f {
        f();
    }
}

static HOOK_ENTERED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
static SWITCHED_IN_HOOK: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// The hook for a race: let B through and wait (at most 1.5 s) for the switch.
fn race_hook(gate: Sender<(u16, u16)>) -> Box<dyn FnMut() + Send> {
    Box::new(move || {
        HOOK_ENTERED.store(true, SeqCst);
        gate.send((800, 600)).unwrap();
        let end = Instant::now() + Duration::from_millis(1500);
        while disconnected() && Instant::now() < end {
            std::thread::sleep(Duration::from_millis(5));
        }
        SWITCHED_IN_HOOK.store(!disconnected(), SeqCst);
    })
}

const VK_B: WPARAM = 0x42;
const SCAN_B: u32 = 0x30;

/// T1, strict: the hook ran at the tag point, the switch could not happen inside it, nothing
/// of A's key reaches B, and a key pressed on B afterwards arrives as its press and release.
#[test]
#[ignore]
fn switch_race_key_strict() {
    unsafe {
        let (srv, h) = start();
        srv.drop_conn(0);
        wait("reconnecting", 3, disconnected);
        *TAG_HOOK.lock().unwrap() = Some(race_hook(srv.gate.clone()));
        key(h, WM_KEYDOWN, VK_A, klp(SCAN_A, false, false));
        let entered = HOOK_ENTERED.load(SeqCst);
        let switched = SWITCHED_IN_HOOK.load(SeqCst);
        let _ = TAG_HOOK.lock().unwrap().take();
        if !entered {
            srv.gate.send((800, 600)).unwrap();
        }
        wait("reconnected to B", 5, || !disconnected() && sh().size() == (800, 600));
        key(h, WM_KEYUP, VK_A, klp(SCAN_A, true, true));
        key(h, WM_KEYDOWN, VK_B, klp(SCAN_B, false, false));
        key(h, WM_KEYUP, VK_B, klp(SCAN_B, true, true));
        std::thread::sleep(Duration::from_millis(300));
        let b = keys_on(&srv.log(1));
        println!("hook entered={entered} switched inside hook={switched} B keys={b:?}");
        assert!(entered, "hook not reached: no tag point");
        assert!(!switched, "the writer switched between the tag read and the write");
        assert_eq!(b, [(true, 0x62), (false, 0x62)], "B: exactly the new key's press and release");
    }
}

/// Pointer race: a wheel during the reconnect (the wheel isn't stopped by the card) while A's
/// left button is held; the switch is let through at the tag point. B never sees A's button.
#[test]
#[ignore]
fn switch_race_pointer() {
    unsafe {
        let (srv, h) = start();
        mouse(h, WM_LBUTTONDOWN, mlp(100, 100));
        wait("A got the press", 3, || ptrs_on(&srv.log(0)).len() == 1);
        srv.drop_conn(0);
        wait("reconnecting", 3, disconnected);
        *TAG_HOOK.lock().unwrap() = Some(race_hook(srv.gate.clone()));
        wheel(false, 120);
        let entered = HOOK_ENTERED.load(SeqCst);
        let switched = SWITCHED_IN_HOOK.load(SeqCst);
        let _ = TAG_HOOK.lock().unwrap().take();
        if !entered {
            srv.gate.send((800, 600)).unwrap();
        }
        wait("reconnected to B", 5, || !disconnected() && sh().size() == (800, 600));
        wheel(false, 120);
        mouse(h, WM_MOUSEMOVE, mlp(640, 360));
        std::thread::sleep(Duration::from_millis(300));
        let b = ptrs_on(&srv.log(1));
        println!("hook entered={entered} switched inside hook={switched} B={b:?}");
        assert!(entered && !switched, "entered={entered} switched={switched}");
        assert!(b.iter().all(|p| p.0 & 1 == 0 && p.1 < 800 && p.2 < 600), "B: {b:?}");
        assert_eq!(b.last(), Some(&(0, 400, 300)));
    }
}

/// Left and middle together in one window, one connection.
#[test]
#[ignore]
fn left_middle_together() {
    unsafe {
        let (srv, h) = start();
        for m in [WM_LBUTTONDOWN, WM_MBUTTONDOWN, WM_LBUTTONUP, WM_MBUTTONUP] {
            mouse(h, m, mlp(50, 50));
        }
        std::thread::sleep(Duration::from_millis(300));
        let a = ptrs_on(&srv.log(0));
        println!("A={a:?}");
        assert_eq!(a, [(1, 50, 50), (3, 50, 50), (2, 50, 50), (0, 50, 50)]);
    }
}

/// The new size and the new writer are seen together: just before the switch, the network
/// thread still shows A's connection and A's size.
#[test]
#[ignore]
fn size_published_with_writer() {
    unsafe {
        let (srv, _h) = start();
        let seen: Arc<Mutex<Option<(u32, (u32, u32))>>> = Arc::default();
        let s2 = seen.clone();
        *SWAP_HOOK.lock().unwrap() = Some(Box::new(move || *s2.lock().unwrap() = Some((sh().conn.load(SeqCst), sh().size()))));
        srv.drop_conn(0);
        wait("reconnecting", 3, disconnected);
        srv.gate.send((800, 600)).unwrap();
        wait("reconnected to B", 5, || !disconnected() && sh().size() == (800, 600));
        let got = *seen.lock().unwrap();
        println!("before the switch: (conn, size) = {got:?}; after: ({}, {:?})", sh().conn.load(SeqCst), sh().size());
        assert_eq!(got, Some((0, (1280, 720))), "B's size was public while A's writer was still in place");
    }
}

fn combo_whole_or_none(b: &[(bool, u32)], combo: &[u32]) -> bool {
    let mut want: Vec<(bool, u32)> = combo.iter().map(|&k| (true, k)).collect();
    want.extend(combo.iter().rev().map(|&k| (false, k)));
    b.is_empty() || b == want.as_slice()
}

/// Korean/English toggle (Ctrl+Space) sent while the reconnect switches at the tag point.
#[test]
#[ignore]
fn combo_hangul_race() {
    unsafe {
        let (srv, h) = start();
        srv.drop_conn(0);
        wait("reconnecting", 3, disconnected);
        *TAG_HOOK.lock().unwrap() = Some(race_hook(srv.gate.clone()));
        key(h, WM_KEYDOWN, 0x15, klp(0x72, false, false));
        let entered = HOOK_ENTERED.load(SeqCst);
        let switched = SWITCHED_IN_HOOK.load(SeqCst);
        let _ = TAG_HOOK.lock().unwrap().take();
        if !entered {
            srv.gate.send((800, 600)).unwrap();
        }
        wait("reconnected to B", 5, || !disconnected() && sh().size() == (800, 600));
        std::thread::sleep(Duration::from_millis(300));
        let b = keys_on(&srv.log(1));
        println!("hook entered={entered} switched inside hook={switched} B keys={b:?}");
        assert!(entered, "hook not reached");
        assert!(combo_whole_or_none(&b, &[keys::XK_CONTROL_L, 0x20]), "B got part of Ctrl+Space: {b:?}");
    }
}

/// A menu key combo (Quit App) sent while the reconnect switches at the tag point.
#[test]
#[ignore]
fn combo_menu_race() {
    unsafe {
        let (srv, h) = start();
        srv.drop_conn(0);
        wait("reconnecting", 3, disconnected);
        *TAG_HOOK.lock().unwrap() = Some(race_hook(srv.gate.clone()));
        command(h, M_KEY0 + 2 * 0x10);
        let entered = HOOK_ENTERED.load(SeqCst);
        let switched = SWITCHED_IN_HOOK.load(SeqCst);
        let _ = TAG_HOOK.lock().unwrap().take();
        if !entered {
            srv.gate.send((800, 600)).unwrap();
        }
        wait("reconnected to B", 5, || !disconnected() && sh().size() == (800, 600));
        std::thread::sleep(Duration::from_millis(300));
        let b = keys_on(&srv.log(1));
        println!("hook entered={entered} switched inside hook={switched} combo={:x?} B keys={b:x?}", SPECIAL_KEYS[2].1);
        assert!(entered, "hook not reached");
        assert!(combo_whole_or_none(&b, SPECIAL_KEYS[2].1), "B got part of the combo: {b:x?}");
    }
}

/// Connected: both combos arrive whole and in the same order as before.
#[test]
#[ignore]
fn combo_order_connected() {
    unsafe {
        let (srv, h) = start();
        key(h, WM_KEYDOWN, 0x15, klp(0x72, false, false));
        command(h, M_KEY0 + 2 * 0x10);
        std::thread::sleep(Duration::from_millis(300));
        let a = keys_on(&srv.log(0));
        let q = SPECIAL_KEYS[2].1;
        println!("A keys={a:x?}");
        let mut want = vec![(true, keys::XK_CONTROL_L), (true, 0x20), (false, 0x20), (false, keys::XK_CONTROL_L)];
        want.extend(q.iter().map(|&k| (true, k)));
        want.extend(q.iter().rev().map(|&k| (false, k)));
        assert_eq!(a, want);
    }
}
