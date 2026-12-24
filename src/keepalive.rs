//! Notice a peer that vanished without closing (asleep, powered off, another network): TCP on
//! its own waits minutes for unanswered data, and forever on a quiet connection, so the screen
//! would just stand still. An ssh tunnel has its own check (ServerAliveInterval).
use std::io;
use std::net::TcpStream;

/// How soon a silent peer counts as gone, in seconds: first probe after `idle`, then `count`
/// more, `every` apart. `unanswered`: how long sent data may stay unacknowledged.
#[derive(Clone, Copy)]
pub struct Limits {
    idle: i32,
    every: i32,
    count: i32,
    unanswered: Option<i32>,
}

/// The device being viewed: about 30 s, as over ssh, then the viewer reconnects.
pub const DEVICE: Limits = Limits { idle: 15, every: 5, count: 3, unanswered: Some(30) };
/// Whoever is viewing: longer, so a phone that dozes for a moment keeps its connection.
/// (Data it leaves unread is limited by the writer's own timeout.)
pub const VIEWER: Limits = Limits { idle: 60, every: 10, count: 3, unanswered: None };

#[cfg(target_os = "macos")]
mod sys {
    use std::os::fd::AsRawFd;
    pub const SOCKET: i32 = 0xffff; // SOL_SOCKET
    pub const TCP: i32 = 6;
    pub const ON: i32 = 0x0008; // SO_KEEPALIVE
    pub const IDLE: i32 = 0x10; // TCP_KEEPALIVE
    pub const EVERY: i32 = 0x101; // TCP_KEEPINTVL
    pub const COUNT: i32 = 0x102; // TCP_KEEPCNT
    pub const UNANSWERED: i32 = 0x80; // TCP_RXT_CONNDROPTIME
    extern "C" {
        fn setsockopt(s: i32, level: i32, name: i32, value: *const i32, len: u32) -> i32;
        #[cfg(test)]
        fn getsockopt(s: i32, level: i32, name: i32, value: *mut i32, len: *mut u32) -> i32;
    }
    pub fn set(c: &super::TcpStream, level: i32, name: i32, value: i32) -> bool {
        unsafe { setsockopt(c.as_raw_fd(), level, name, &value, 4) == 0 }
    }
    #[cfg(test)]
    pub fn get(c: &super::TcpStream, level: i32, name: i32) -> i32 {
        let (mut v, mut n) = (0i32, 4u32);
        assert_eq!(unsafe { getsockopt(c.as_raw_fd(), level, name, &mut v, &mut n) }, 0);
        v
    }
}

#[cfg(windows)]
mod sys {
    use std::os::windows::io::AsRawSocket;
    use windows_sys::Win32::Networking::WinSock as ws;
    pub const SOCKET: i32 = ws::SOL_SOCKET;
    pub const TCP: i32 = ws::IPPROTO_TCP;
    pub const ON: i32 = ws::SO_KEEPALIVE;
    pub const IDLE: i32 = ws::TCP_KEEPIDLE;
    pub const EVERY: i32 = ws::TCP_KEEPINTVL;
    pub const COUNT: i32 = ws::TCP_KEEPCNT;
    pub const UNANSWERED: i32 = ws::TCP_MAXRT;
    pub fn set(c: &super::TcpStream, level: i32, name: i32, value: i32) -> bool {
        unsafe { ws::setsockopt(c.as_raw_socket() as _, level, name, (&value as *const i32).cast(), 4) == 0 }
    }
    #[cfg(test)]
    pub fn get(c: &super::TcpStream, level: i32, name: i32) -> i32 {
        let (mut v, mut n) = (0i32, 4i32);
        assert_eq!(unsafe { ws::getsockopt(c.as_raw_socket() as _, level, name, (&mut v as *mut i32).cast(), &mut n) }, 0);
        v
    }
}

/// Best effort: a connection works the same without it.
pub fn watch(c: &TcpStream, l: Limits) {
    #[cfg(any(target_os = "macos", windows))]
    {
        let mut ok = sys::set(c, sys::TCP, sys::IDLE, l.idle);
        ok &= sys::set(c, sys::TCP, sys::EVERY, l.every);
        ok &= sys::set(c, sys::TCP, sys::COUNT, l.count);
        ok &= l.unanswered.is_none_or(|s| sys::set(c, sys::TCP, sys::UNANSWERED, s));
        ok &= sys::set(c, sys::SOCKET, sys::ON, 1);
        if !ok {
            crate::log!("tcp: couldn't set keepalive: {}", io::Error::last_os_error());
        }
    }
    #[cfg(not(any(target_os = "macos", windows)))]
    let _ = (c, l, io::ErrorKind::Other);
}

/// (idle, every, count) if probing is on.
#[cfg(all(test, any(target_os = "macos", windows)))]
pub fn watched(c: &TcpStream) -> Option<(i32, i32, i32)> {
    (sys::get(c, sys::SOCKET, sys::ON) != 0).then(|| (sys::get(c, sys::TCP, sys::IDLE), sys::get(c, sys::TCP, sys::EVERY), sys::get(c, sys::TCP, sys::COUNT)))
}

#[cfg(all(test, any(target_os = "macos", windows)))]
mod tests {
    use super::*;

    #[test]
    fn a_silent_peer_is_probed() {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let c = TcpStream::connect(l.local_addr().unwrap()).unwrap();
        assert_eq!(watched(&c), None, "off unless asked");
        watch(&c, DEVICE);
        assert_eq!(watched(&c), Some((15, 5, 3)));
        assert_eq!(sys::get(&c, sys::TCP, sys::UNANSWERED), 30);
        watch(&c, VIEWER);
        assert_eq!(watched(&c), Some((60, 10, 3)));
    }
}
