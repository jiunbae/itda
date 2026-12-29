//! "Share this PC": what Windows provides to the VNC server in server.rs, so other devices
//! (Itda on another PC, the web viewer, macOS Screen Sharing, any VNC client) can see and
//! control this PC.
//!
//! One capture of the whole virtual desktop (all monitors; Desktop Duplication, else GDI)
//! shared by all viewers, SendInput for mouse and keyboard, the clipboard, the on-screen
//! "allow?" prompt, and the sound output for viewers that listen (audio_win.rs).

pub use crate::server::{kick_all, open_local, running, start, stop, viewers, Config, ON_CHANGE};
use std::collections::HashMap;
use std::net::SocketAddr;
use std::ptr::null_mut;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use windows_sys::Win32::Foundation::*;
use windows_sys::Win32::Graphics::Gdi::*;
use windows_sys::Win32::System::DataExchange::*;
use windows_sys::Win32::System::Memory::{GlobalAlloc, GlobalLock, GlobalUnlock, GMEM_MOVEABLE};
use windows_sys::Win32::UI::Input::Ime::ImmGetDefaultIMEWnd;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::*;
use windows_sys::Win32::UI::WindowsAndMessaging::*;

/// The PC's sound for viewers that ask for it (WASAPI loopback).
pub(crate) use crate::audio_win::{audio_capture, audio_supported};

pub(crate) const KIND: &str = "PC";
pub(crate) const MDNS_TXT: &[(&str, &str)] = &[("itda", "1"), ("os", "windows")];

pub(crate) fn name() -> String {
    std::env::var("COMPUTERNAME").unwrap_or_else(|_| "Windows".into())
}

pub(crate) fn ready() -> std::io::Result<()> {
    Ok(())
}

/// Whether a viewer's mouse and keyboard work here.
pub(crate) fn can_control() -> bool {
    true
}

pub(crate) fn clipboard_seq() -> u64 {
    unsafe { GetClipboardSequenceNumber() as u64 }
}

/// Media Foundation's H.264 encoder, when this PC has it (else ZRLE), for a w×h screen
/// encoded at vw×vh.
pub(crate) fn video(w: usize, h: usize, vw: usize, vh: usize) -> Option<crate::server::Video> {
    crate::h264_win::video(w, h, vw, vh)
}

/// The question on this PC's screen: true for "Yes". It's answered "No" once `over` says so
/// (a message box has no time limit of its own).
pub(crate) fn ask_user(peer: &SocketAddr, over: impl Fn() -> bool + Send + 'static) -> bool {
    ask_text(&tr!("pcshare.askText", peer = peer.ip()), over)
}

/// `ask_user` with its own words.
pub(crate) fn ask_text(text: &str, over: impl Fn() -> bool + Send + 'static) -> bool {
    /// Presses No on the thread's message box.
    unsafe extern "system" fn no(h: HWND, _: LPARAM) -> BOOL {
        let mut class = [0u16; 8];
        let n = GetClassNameW(h, class.as_mut_ptr(), class.len() as i32);
        if String::from_utf16_lossy(&class[..n.max(0) as usize]) == "#32770" {
            PostMessageW(h, WM_COMMAND, IDNO as usize, 0);
        }
        1
    }
    let t = crate::ui::wide(text);
    let title = crate::ui::wide(tr!("pcshare.askTitle"));
    let asking = unsafe { windows_sys::Win32::System::Threading::GetCurrentThreadId() };
    let (answered, answer) = std::sync::mpsc::channel::<()>();
    let watch = std::thread::spawn(move || {
        while answer.recv_timeout(Duration::from_millis(200)) == Err(std::sync::mpsc::RecvTimeoutError::Timeout) {
            if over() {
                unsafe { EnumThreadWindows(asking, Some(no), 0) };
            }
        }
    });
    let yes = unsafe { MessageBoxW(null_mut(), t.as_ptr(), title.as_ptr(), MB_YESNO | MB_ICONQUESTION | MB_TOPMOST | MB_SETFOREGROUND | MB_SYSTEMMODAL) == IDYES };
    drop(answered);
    let _ = watch.join(); // (it looks at the viewer's socket: done before that's used again)
    yes
}

// ---------------------------------------------------------------- capture

/// This PC's displays in desktop coordinates: (id, left, top, right, bottom). The id is a
/// hash of the display's device name, so it stays with the display when the layout changes.
pub(crate) fn monitors() -> Vec<(u32, i32, i32, i32, i32)> {
    unsafe extern "system" fn each(m: HMONITOR, _: HDC, _: *mut RECT, data: LPARAM) -> BOOL {
        let list = &mut *(data as *mut Vec<(u32, i32, i32, i32, i32)>);
        let mut info: MONITORINFOEXW = std::mem::zeroed();
        info.monitorInfo.cbSize = size_of::<MONITORINFOEXW>() as u32;
        if GetMonitorInfoW(m, &mut info as *mut MONITORINFOEXW as *mut MONITORINFO) != 0 {
            let r = info.monitorInfo.rcMonitor;
            let id = info.szDevice.iter().take_while(|&&c| c != 0).fold(0x811c_9dc5u32, |h, &c| (h ^ c as u32).wrapping_mul(0x0100_0193));
            list.push((id, r.left, r.top, r.right, r.bottom));
        }
        1
    }
    let mut list: Vec<(u32, i32, i32, i32, i32)> = Vec::new();
    unsafe { EnumDisplayMonitors(null_mut(), std::ptr::null(), Some(each), &mut list as *mut _ as LPARAM) };
    list
}

/// The one capture all viewers share: a display can be duplicated only once per process,
/// and one capture is cheaper anyway. Each viewer diffs it against its own last frame.
/// Released (duplication included) when the last viewer leaves.
pub(crate) fn capture() -> Arc<Mutex<Capture>> {
    static SHARED: Mutex<std::sync::Weak<Mutex<Capture>>> = Mutex::new(std::sync::Weak::new());
    let mut g = SHARED.lock().unwrap();
    g.upgrade().unwrap_or_else(|| {
        let c = Arc::new(Mutex::new(Capture::new()));
        *g = Arc::downgrade(&c);
        c
    })
}

pub(crate) struct Capture {
    pub(crate) x: i32,
    pub(crate) y: i32,
    pub(crate) w: usize,
    pub(crate) h: usize,
    mdc: HDC,
    bmp: HBITMAP,
    bits: *mut u32,
    /// Desktop Duplication, when it works; else (and while it's being retried) GDI.
    dup: Option<crate::dxgi::Dup>,
    dup_retry: Instant,
    /// The pixels the drawn-in cursor covers, to put back before the next frame:
    /// duplication only refreshes what changed on the screen.
    under: Option<([i32; 4], Vec<u32>)>,
    gdi_logged: bool,
    /// Why Windows keeps the screen from us (blocked.rs), when to look again, and whether the
    /// picture says so yet.
    blocked: Option<crate::blocked::Why>,
    blocked_check: Instant,
    notice: bool,
    /// A picture set by a test, instead of the screen.
    #[cfg(test)]
    fixed: Option<Vec<u32>>,
}

// GDI objects and the D3D context are used by one viewer's thread at a time (the mutex).
unsafe impl Send for Capture {}

/// A fixed picture in place of the screen, as host_mac.rs has.
#[cfg(test)]
pub(crate) fn fixed_capture(w: usize, h: usize, pixels: Vec<u32>) -> Capture {
    assert_eq!(pixels.len(), w * h);
    Capture { x: 0, y: 0, w, h, mdc: null_mut(), bmp: null_mut(), bits: null_mut(), dup: None, dup_retry: Instant::now(), under: None, gdi_logged: false, blocked: None, blocked_check: Instant::now(), notice: false, fixed: Some(pixels) }
}

/// (Windows has no frame-arrival signal: its pump captures on a timer.)
pub(crate) fn on_frame(_wake: Box<dyn Fn() + Send>) -> u64 {
    0
}
pub(crate) fn off_frame(_id: u64) {}

/// Where the pointer is (desktop coordinates) and which cursor it shows (0: hidden).
fn pointer() -> Option<crate::server::Pointer> {
    unsafe {
        let mut ci: CURSORINFO = std::mem::zeroed();
        ci.cbSize = size_of::<CURSORINFO>() as u32;
        if GetCursorInfo(&mut ci) == 0 {
            return None;
        }
        let shape = if ci.flags & CURSOR_SHOWING != 0 { ci.hCursor as usize } else { 0 };
        Some(crate::server::Pointer { shape, x: ci.ptScreenPos.x, y: ci.ptScreenPos.y })
    }
}

/// The pixels of cursor `shape` (from `pointer`), drawn once on black and once on white so
/// alpha and monochrome cursors both come out right. None if it's gone meanwhile.
pub(crate) fn cursor_shape(shape: usize) -> Option<crate::enc::Cursor> {
    if shape == 0 {
        return Some(crate::enc::Cursor::hidden());
    }
    unsafe {
        let hc = shape as HCURSOR;
        let mut ii: ICONINFO = std::mem::zeroed();
        if GetIconInfo(hc, &mut ii) == 0 {
            return None;
        }
        let mut bm: BITMAP = std::mem::zeroed();
        let size = (GetObjectW(ii.hbmMask, size_of::<BITMAP>() as i32, &mut bm as *mut BITMAP as _) != 0)
            .then(|| (bm.bmWidth, if ii.hbmColor.is_null() { bm.bmHeight / 2 } else { bm.bmHeight }));
        let (hx, hy) = (ii.xHotspot, ii.yHotspot);
        if !ii.hbmMask.is_null() {
            DeleteObject(ii.hbmMask);
        }
        if !ii.hbmColor.is_null() {
            DeleteObject(ii.hbmColor);
        }
        let (w, h) = size.filter(|&(w, h)| (1..=256).contains(&w) && (1..=256).contains(&h))?;
        let screen = GetDC(null_mut());
        let dc = CreateCompatibleDC(screen);
        ReleaseDC(null_mut(), screen);
        let on = |ground: u32| -> Option<Vec<u32>> {
            let bi = crate::fb::dib_info(w, h);
            let mut bits = null_mut();
            let bmp = CreateDIBSection(dc, &bi, DIB_RGB_COLORS, &mut bits, null_mut(), 0);
            if bmp.is_null() || bits.is_null() {
                return None;
            }
            let px = std::slice::from_raw_parts_mut(bits as *mut u32, (w * h) as usize);
            px.fill(ground);
            let old = SelectObject(dc, bmp);
            let drawn = DrawIconEx(dc, 0, 0, hc, 0, 0, 0, null_mut(), DI_NORMAL) != 0;
            GdiFlush();
            let out = drawn.then(|| px.iter().map(|p| p & 0x00ff_ffff).collect());
            SelectObject(dc, old);
            DeleteObject(bmp);
            out
        };
        let black = on(0);
        let white = on(0x00ff_ffff);
        DeleteDC(dc);
        let (black, white) = (black?, white?);
        Some(crate::enc::Cursor::from_black_white(w as u16, h as u16, hx as u16, hy as u16, &black, &white))
    }
}

impl Capture {
    fn new() -> Capture {
        let mut c = Capture { x: 0, y: 0, w: 0, h: 0, mdc: null_mut(), bmp: null_mut(), bits: null_mut(), dup: None, dup_retry: Instant::now(), under: None, gdi_logged: false, blocked: None, blocked_check: Instant::now(), notice: false, #[cfg(test)] fixed: None };
        c.fit();
        c
    }

    /// A new picture for a `fixed_capture` (tests): the next grab takes it.
    #[cfg(test)]
    pub(crate) fn set_pixels(&mut self, pixels: Vec<u32>) {
        assert_eq!(pixels.len(), self.w * self.h);
        self.fixed = Some(pixels);
    }

    /// (Re)size to the virtual desktop (all monitors).
    pub(crate) fn fit(&mut self) {
        #[cfg(test)]
        if self.fixed.is_some() {
            return;
        }
        let (x, y, w, h) = unsafe {
            (
                GetSystemMetrics(SM_XVIRTUALSCREEN),
                GetSystemMetrics(SM_YVIRTUALSCREEN),
                GetSystemMetrics(SM_CXVIRTUALSCREEN).max(1) as usize,
                GetSystemMetrics(SM_CYVIRTUALSCREEN).max(1) as usize,
            )
        };
        self.fit_to(x, y, w, h);
    }

    fn fit_to(&mut self, x: i32, y: i32, mut w: usize, mut h: usize) {
        if (x, y, w, h) == (self.x, self.y, self.w, self.h) && !self.bmp.is_null() {
            return;
        }
        self.free();
        unsafe {
            let screen = GetDC(null_mut());
            self.mdc = CreateCompatibleDC(screen);
            let bi = crate::fb::dib_info(w as i32, h as i32);
            let mut bits = null_mut();
            self.bmp = CreateDIBSection(screen, &bi, DIB_RGB_COLORS, &mut bits, null_mut(), 0);
            self.bits = bits as *mut u32;
            if self.bmp.is_null() || bits.is_null() {
                // No memory: one black pixel (`grab`) until the next try, at the next grab.
                if (self.w, self.h) != (1, 1) {
                    crate::log!("capture: no memory for {w}x{h} (error {})", GetLastError());
                }
                self.free();
                self.bits = null_mut();
                (w, h) = (1, 1);
            } else {
                SelectObject(self.mdc, self.bmp);
            }
            ReleaseDC(null_mut(), screen);
        }
        (self.x, self.y, self.w, self.h) = (x, y, w, h);
        // New layout: displays moved, and the new buffer starts empty.
        self.dup = None;
        self.dup_retry = Instant::now();
        self.under = None;
        self.notice = false;
    }

    /// The pointer in framebuffer coordinates (server.rs: viewers that draw it get its shape).
    pub(crate) fn pointer(&self) -> Option<crate::server::Pointer> {
        pointer().map(|p| crate::server::Pointer { x: p.x - self.x, y: p.y - self.y, ..p })
    }

    /// Whether a frame may have changed since a grab: Windows can only tell by grabbing.
    pub(crate) fn fresh_since(&self, _seen: u64) -> bool {
        true
    }

    pub(crate) fn generation(&self) -> u64 {
        0
    }

    /// The current picture; `cursor`: with the pointer drawn in (for a viewer that doesn't
    /// draw it itself, or when someone else is moving it, see server.rs).
    pub(crate) fn grab(&mut self, cursor: bool) -> (usize, usize, &[u32]) {
        self.fit();
        #[cfg(test)]
        if let Some(px) = &self.fixed {
            return (self.w, self.h, px);
        }
        if self.bits.is_null() {
            return (1, 1, &[0]);
        }
        unsafe {
            let (w, h) = (self.w, self.h);
            let px = std::slice::from_raw_parts_mut(self.bits, w * h);
            if Instant::now() >= self.blocked_check {
                self.blocked_check = Instant::now() + Duration::from_millis(250);
                let blocked = crate::blocked::now();
                if blocked != self.blocked {
                    crate::log!("capture: the screen {}", blocked.map_or("can be shown again".into(), |b| format!("can't be shown ({b:?})")));
                    // Either way the next picture is a whole new one.
                    (self.blocked, self.notice) = (blocked, false);
                    (self.dup, self.dup_retry, self.under) = (None, Instant::now(), None);
                }
            }
            if let Some(why) = self.blocked {
                if !self.notice {
                    let screens: Vec<[i32; 4]> = monitors().iter().map(|&(_, l, t, r, b)| [l - self.x, t - self.y, r - self.x, b - self.y]).collect();
                    crate::blocked::draw(self.mdc, w as i32, h as i32, &screens, why);
                    for p in px.iter_mut() {
                        *p &= 0x00ff_ffff;
                    }
                    self.notice = true;
                }
                return (w, h, px);
            }
            if let Some(([x, y, cw, ch], saved)) = self.under.take() {
                for r in 0..ch as usize {
                    let o = (y as usize + r) * w + x as usize;
                    px[o..o + cw as usize].copy_from_slice(&saved[r * cw as usize..(r + 1) * cw as usize]);
                }
            }
            // Duplication delivers changes only, so a new one starts from a whole GDI frame
            // (its own first frame is whole too).
            let mut gdi = self.dup.is_none();
            if self.dup.is_none() && Instant::now() >= self.dup_retry {
                match crate::dxgi::Dup::new() {
                    Ok(d) => {
                        crate::log!("capture: desktop duplication");
                        self.dup = Some(d);
                    }
                    Err(e) => {
                        if !self.gdi_logged {
                            crate::log!("capture: GDI ({e})");
                            self.gdi_logged = true;
                        }
                        self.dup_retry = Instant::now() + Duration::from_secs(2);
                    }
                }
            }
            if !gdi {
                if let Some(d) = &mut self.dup {
                    if d.update(px, w, h, self.x, self.y).is_err() {
                        crate::log!("capture: desktop duplication lost");
                        self.gdi_logged = false;
                        self.dup = None;
                        self.dup_retry = Instant::now() + Duration::from_millis(500);
                        gdi = true;
                    }
                }
            }
            if gdi {
                let screen = GetDC(null_mut());
                BitBlt(self.mdc, 0, 0, w as i32, h as i32, screen, self.x, self.y, SRCCOPY | CAPTUREBLT);
                ReleaseDC(null_mut(), screen);
                GdiFlush();
                for p in px.iter_mut() {
                    *p &= 0x00ff_ffff;
                }
            }
            // Neither capture includes the cursor: draw it in, keeping what it covers.
            let mut ci: CURSORINFO = std::mem::zeroed();
            ci.cbSize = size_of::<CURSORINFO>() as u32;
            if cursor && GetCursorInfo(&mut ci) != 0 && ci.flags & CURSOR_SHOWING != 0 {
                let mut ii: ICONINFO = std::mem::zeroed();
                if GetIconInfo(ci.hCursor, &mut ii) != 0 {
                    let mut bm: BITMAP = std::mem::zeroed();
                    let (bw, bh) = if GetObjectW(ii.hbmMask, size_of::<BITMAP>() as i32, &mut bm as *mut BITMAP as _) != 0 {
                        (bm.bmWidth, if ii.hbmColor.is_null() { bm.bmHeight / 2 } else { bm.bmHeight })
                    } else {
                        (64, 64)
                    };
                    let (cx, cy) = (ci.ptScreenPos.x - self.x - ii.xHotspot as i32, ci.ptScreenPos.y - self.y - ii.yHotspot as i32);
                    let (x0, y0) = (cx.max(0), cy.max(0));
                    let (x1, y1) = ((cx + bw).min(w as i32), (cy + bh).min(h as i32));
                    if x0 < x1 && y0 < y1 {
                        let (rw, rh) = ((x1 - x0) as usize, (y1 - y0) as usize);
                        let mut saved = Vec::with_capacity(rw * rh);
                        for r in 0..rh {
                            let o = (y0 as usize + r) * w + x0 as usize;
                            saved.extend_from_slice(&px[o..o + rw]);
                        }
                        DrawIconEx(self.mdc, cx, cy, ci.hCursor, 0, 0, 0, null_mut(), DI_NORMAL);
                        GdiFlush();
                        for r in 0..rh {
                            let o = (y0 as usize + r) * w + x0 as usize;
                            for p in &mut px[o..o + rw] {
                                *p &= 0x00ff_ffff;
                            }
                        }
                        self.under = Some(([x0, y0, rw as i32, rh as i32], saved));
                    }
                    if !ii.hbmMask.is_null() {
                        DeleteObject(ii.hbmMask);
                    }
                    if !ii.hbmColor.is_null() {
                        DeleteObject(ii.hbmColor);
                    }
                }
            }
            (w, h, px)
        }
    }

    fn free(&mut self) {
        unsafe {
            if !self.mdc.is_null() {
                DeleteDC(self.mdc);
            }
            if !self.bmp.is_null() {
                DeleteObject(self.bmp);
            }
        }
        self.mdc = null_mut();
        self.bmp = null_mut();
    }
}

impl Drop for Capture {
    fn drop(&mut self) {
        self.free();
    }
}

// ---------------------------------------------------------------- input

/// Longest a modifier may stay down without any other key, and how long a silent viewer
/// may hold one (see `read_client`).
pub(crate) const MOD_HOLD_MAX: Duration = Duration::from_secs(15);
pub(crate) const MOD_QUIET: Duration = Duration::from_secs(4);

pub(crate) struct Input {
    cmd_as_ctrl: bool,
    view_only: bool,
    buttons: u8,
    /// The buttons were pressed on a PC set to a left-handed mouse.
    swapped: bool,
    /// keysym → what we pressed for it, so the release matches.
    down: HashMap<u32, Pressed>,
    /// Last key event, for releasing forgotten modifiers.
    pub(crate) last_key: Instant,
    /// Jamo from a viewer typing Korean, composed into syllables (src/hangul.rs).
    hangul: crate::hangul::Composer,
}

#[derive(Clone, Copy)]
enum Pressed {
    Vk(u16, bool),
    Unicode(u16),
}

/// What tests would have typed and clicked: (virtual key, flags) or (0, mouse flags).
#[cfg(test)]
thread_local!(pub(crate) static SENT: std::cell::RefCell<Vec<(u16, u32)>> = const { std::cell::RefCell::new(Vec::new()) });

#[cfg(test)]
fn send(inputs: &[INPUT]) {
    SENT.with(|s| s.borrow_mut().extend(inputs.iter().map(|i| unsafe {
        if i.r#type == INPUT_KEYBOARD { (i.Anonymous.ki.wVk, i.Anonymous.ki.dwFlags) } else { (0, i.Anonymous.mi.dwFlags) }
    })));
}

/// Whether this PC swaps the left and right buttons (Windows' "primary button" setting).
#[cfg(not(test))]
fn swapped_buttons() -> bool {
    unsafe { GetSystemMetrics(SM_SWAPBUTTON) != 0 }
}
#[cfg(test)]
thread_local!(static SWAPPED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) });
#[cfg(test)]
fn swapped_buttons() -> bool {
    SWAPPED.get()
}

#[cfg(not(test))]
fn send(inputs: &[INPUT]) {
    let n = unsafe { SendInput(inputs.len() as u32, inputs.as_ptr(), size_of::<INPUT>() as i32) };
    if n == 0 {
        // Blocked: no input desktop (locked/secure screen) or an elevated window has focus.
        static WARNED: AtomicBool = AtomicBool::new(false);
        if !WARNED.swap(true, Relaxed) {
            crate::log!("share: input blocked by Windows (error {}); is the screen locked or an admin window focused?", unsafe { GetLastError() });
        }
    }
}

fn key_input(vk: u16, scan: u16, flags: KEYBD_EVENT_FLAGS) -> INPUT {
    let mut i: INPUT = unsafe { std::mem::zeroed() };
    i.r#type = INPUT_KEYBOARD;
    i.Anonymous.ki = KEYBDINPUT { wVk: vk, wScan: scan, dwFlags: flags, time: 0, dwExtraInfo: 0 };
    i
}

/// The keyboard layout of the window being typed into, when it is Korean and its input method
/// is composing Hangul (한/영 is on 한).
#[cfg(not(test))]
fn hangul_layout() -> Option<HKL> {
    unsafe {
        let window = GetForegroundWindow();
        let layout = GetKeyboardLayout(GetWindowThreadProcessId(window, null_mut()));
        if layout as usize & 0xffff != 0x0412 {
            return None;
        }
        let ime = ImmGetDefaultIMEWnd(window);
        // (A program that doesn't answer isn't waited for: its keys are characters, as before.)
        let ask = |what: usize| {
            let mut answer = 0usize;
            let ok = !ime.is_null() && SendMessageTimeoutW(ime, WM_IME_CONTROL, what, 0, SMTO_ABORTIFHUNG, 100, &mut answer) != 0;
            ok.then_some(answer)
        };
        const GET_CONVERSION_MODE: usize = 1;
        const GET_OPEN_STATUS: usize = 5;
        const NATIVE: usize = 1;
        (ask(GET_OPEN_STATUS)? != 0 && ask(GET_CONVERSION_MODE)? & NATIVE != 0).then_some(layout)
    }
}

#[cfg(test)]
thread_local!(static HANGUL_ON: std::cell::Cell<bool> = const { std::cell::Cell::new(false) });

/// (Tests say whether it composes; the keys are found on a US layout, the same as the Korean one.)
#[cfg(test)]
fn hangul_layout() -> Option<HKL> {
    let layout = || unsafe { LoadKeyboardLayoutW(crate::ui::wide("00000409").as_ptr(), KLF_NOTELLSHELL) };
    HANGUL_ON.with(|on| on.get()).then(layout)
}

/// The key (and whether with Shift) to press for `ch` instead of typing it as a character,
/// while the Korean input method composes: it composes from keys only, so a viewer's 'g', 'k',
/// 's' stayed "gks" with 한 on. Digits, marks and spaces too: typed as characters among keys,
/// they land out of order ("1 한" for "한 1").
fn composing_key(ch: char, shortcut: bool) -> Option<(u16, bool)> {
    if shortcut || !(' '..='~').contains(&ch) {
        return None;
    }
    let key = unsafe { VkKeyScanExW(ch as u16, hangul_layout()?) };
    // (-1: no such key. More than Shift: AltGr characters, which Korean has none of.)
    (key != -1 && key >> 8 & !1 == 0).then_some(((key & 0xff) as u16, key >> 8 & 1 != 0))
}

impl Input {
    pub(crate) fn new(cmd_as_ctrl: bool, view_only: bool) -> Input {
        Input { cmd_as_ctrl, view_only, buttons: 0, swapped: false, down: HashMap::new(), last_key: Instant::now(), hangul: Default::default() }
    }

    fn is_modifier(p: &Pressed) -> bool {
        matches!(p, Pressed::Vk(vk, _) if [VK_LCONTROL, VK_RCONTROL, VK_LMENU, VK_RMENU, VK_LWIN, VK_RWIN, VK_LSHIFT, VK_RSHIFT].contains(vk))
    }

    pub(crate) fn release_modifiers(&mut self, why: &str) {
        let held: Vec<u32> = self.down.iter().filter(|(_, p)| Self::is_modifier(p)).map(|(s, _)| *s).collect();
        for s in held {
            if let Some(p) = self.down.remove(&s) {
                Self::release(p);
            }
        }
        crate::log!("share: released modifier keys ({why})");
    }

    fn special(&self, sym: u32) -> Option<(u16, bool)> {
        // (virtual key, extended)
        Some(match sym {
            0xff08 => (VK_BACK, false),
            0xff09 => (VK_TAB, false),
            0xff0d => (VK_RETURN, false),
            0xff8d => (VK_RETURN, true),
            0xff13 => (VK_PAUSE, false),
            0xff14 => (VK_SCROLL, false),
            0xff1b => (VK_ESCAPE, false),
            0xffff => (VK_DELETE, true),
            0xff50 => (VK_HOME, true),
            0xff51 => (VK_LEFT, true),
            0xff52 => (VK_UP, true),
            0xff53 => (VK_RIGHT, true),
            0xff54 => (VK_DOWN, true),
            0xff55 => (VK_PRIOR, true),
            0xff56 => (VK_NEXT, true),
            0xff57 => (VK_END, true),
            0xff61 => (VK_SNAPSHOT, false),
            0xff63 => (VK_INSERT, true),
            0xff67 => (VK_APPS, true),
            0xff7f => (VK_NUMLOCK, false),
            0xffaa => (VK_MULTIPLY, false),
            0xffab => (VK_ADD, false),
            0xffad => (VK_SUBTRACT, false),
            0xffae => (VK_DECIMAL, false),
            0xffaf => (VK_DIVIDE, true),
            0xffb0..=0xffb9 => (VK_NUMPAD0 + (sym - 0xffb0) as u16, false),
            0xffbe..=0xffc9 => (VK_F1 + (sym - 0xffbe) as u16, false),
            0xffe1 => (VK_LSHIFT, false),
            0xffe2 => (VK_RSHIFT, false),
            0xffe3 => (VK_LCONTROL, false),
            0xffe4 => (VK_RCONTROL, true),
            0xffe5 => (VK_CAPITAL, false),
            0xffe7 | 0xffe9 => (VK_LMENU, false),
            0xffe8 | 0xffea => (VK_RMENU, true),
            0xffeb | 0xffec if self.cmd_as_ctrl => (VK_LCONTROL, false),
            0xffeb | crate::enc::XK_WIN_L => (VK_LWIN, true),
            0xffec | crate::enc::XK_WIN_R => (VK_RWIN, true),
            0xff7e => (VK_LMENU, false), // Mode_switch: a Mac's left ⌥, as noVNC sends it
            0xff31 => (VK_HANGUL, false),
            0xff34 => (VK_HANJA, false),
            // The number pad with NumLock off.
            0xff95 => (VK_HOME, false),
            0xff96 => (VK_LEFT, false),
            0xff97 => (VK_UP, false),
            0xff98 => (VK_RIGHT, false),
            0xff99 => (VK_DOWN, false),
            0xff9a => (VK_PRIOR, false),
            0xff9b => (VK_NEXT, false),
            0xff9c => (VK_END, false),
            0xff9d => (VK_CLEAR, false),
            0xff9e => (VK_INSERT, false),
            0xff9f => (VK_DELETE, false),
            _ => return None,
        })
    }

    pub(crate) fn modifiers_held(&self) -> bool {
        self.down.values().any(|p| matches!(p, Pressed::Vk(vk, _) if [VK_LCONTROL, VK_RCONTROL, VK_LMENU, VK_RMENU, VK_LWIN, VK_RWIN].contains(vk)))
    }

    pub(crate) fn key(&mut self, down: bool, sym: u32) {
        if self.view_only {
            return;
        }
        self.last_key = Instant::now();
        let mut sym = sym;
        if let Some(j) = crate::hangul::jamo(sym) {
            // A viewer typing Korean. With Ctrl/Alt/Win held it is a shortcut on that key
            // (Ctrl+ㅊ is Ctrl+C), released the same way; otherwise the syllable grows.
            let key = crate::hangul::latin(j).map(|l| l as u32);
            match key {
                Some(k) if (down && self.modifiers_held()) || (!down && self.down.contains_key(&k)) => {
                    self.hangul.reset();
                    sym = k;
                }
                _ => {
                    if down {
                        let edit = self.hangul.feed(j);
                        for _ in 0..edit.back {
                            send(&[key_input(VK_BACK, 0, 0), key_input(VK_BACK, 0, KEYEVENTF_KEYUP)]);
                        }
                        let mut b = [0u16; 2];
                        for ch in edit.text.chars() {
                            for u in ch.encode_utf16(&mut b).iter().copied() {
                                send(&[key_input(0, u, KEYEVENTF_UNICODE), key_input(0, u, KEYEVENTF_UNICODE | KEYEVENTF_KEYUP)]);
                            }
                        }
                    }
                    return;
                }
            }
        } else if down && !(0xffe1..=0xffee).contains(&sym) && sym != 0xfe03 {
            self.hangul.reset(); // any other key (not Shift and the like) ends the syllable
        }
        if !down {
            if let Some(p) = self.down.remove(&sym) {
                Self::release(p);
            }
            return;
        }
        let pressed = if let Some((vk, ext)) = self.special(sym) {
            Pressed::Vk(vk, ext)
        } else if (0xfd00..=0xffff).contains(&sym) {
            // Another function key: not the character with its number ('ｾ' for a Mac's ⌥). AltGr
            // (0xfe03) too: what it types arrives as its own character.
            return;
        } else {
            let Some(ch) = crate::keysym::typed(sym) else { return };
            if let Some((vk, shift)) = composing_key(ch, self.modifiers_held()) {
                self.composing(sym, vk, shift);
                return;
            }
            if self.modifiers_held() && ch.is_ascii_alphanumeric() {
                // Shortcuts (Ctrl+C, Alt+F…) need real keys, not Unicode characters.
                Pressed::Vk(ch.to_ascii_uppercase() as u16, false)
            } else if self.modifiers_held() {
                let vk = unsafe { VkKeyScanW(ch as u16) };
                if vk == -1 {
                    return;
                }
                Pressed::Vk((vk & 0xff) as u16, false)
            } else {
                let mut b = [0u16; 2];
                let s = ch.encode_utf16(&mut b);
                if s.len() != 1 {
                    // Outside the BMP: send the surrogate pair as one keystroke.
                    send(&[key_input(0, s[0], KEYEVENTF_UNICODE), key_input(0, s[1], KEYEVENTF_UNICODE)]);
                    return;
                }
                Pressed::Unicode(s[0])
            }
        };
        match pressed {
            Pressed::Vk(vk, ext) => send(&[key_input(vk, 0, if ext { KEYEVENTF_EXTENDEDKEY } else { 0 })]),
            Pressed::Unicode(u) => send(&[key_input(0, u, KEYEVENTF_UNICODE)]),
        }
        self.down.insert(sym, pressed);
    }

    /// Press a real key for the Korean input method (`composing_key`), with Shift as the
    /// character needs it when that differs from what the viewer holds.
    fn composing(&mut self, sym: u32, vk: u16, shift: bool) {
        let held: Vec<u16> = self.down.values().filter_map(|p| match p {
            Pressed::Vk(vk, _) if [VK_LSHIFT, VK_RSHIFT].contains(vk) => Some(*vk),
            _ => None,
        }).collect();
        // (A letter's case doesn't matter there, only the Shift key: 'R' from Caps Lock is ㄱ.)
        let letter = (VK_A..=VK_Z).contains(&vk);
        let press = key_input(vk, 0, 0);
        match (shift, held.is_empty()) {
            _ if letter => send(&[press]),
            (true, true) => send(&[key_input(VK_LSHIFT, 0, 0), press, key_input(VK_LSHIFT, 0, KEYEVENTF_KEYUP)]),
            (false, false) => {
                let mut keys: Vec<INPUT> = held.iter().map(|&k| key_input(k, 0, KEYEVENTF_KEYUP)).collect();
                keys.push(press);
                keys.extend(held.iter().map(|&k| key_input(k, 0, 0)));
                send(&keys);
            }
            _ => send(&[press]),
        }
        self.down.insert(sym, Pressed::Vk(vk, false));
    }

    fn release(p: Pressed) {
        match p {
            Pressed::Vk(vk, ext) => send(&[key_input(vk, 0, KEYEVENTF_KEYUP | if ext { KEYEVENTF_EXTENDEDKEY } else { 0 })]),
            Pressed::Unicode(u) => send(&[key_input(0, u, KEYEVENTF_UNICODE | KEYEVENTF_KEYUP)]),
        }
    }

    pub(crate) fn pointer(&mut self, mask: u8, x: u16, y: u16) {
        let (vw, vh) = unsafe { (GetSystemMetrics(SM_CXVIRTUALSCREEN).max(2) as i64, GetSystemMetrics(SM_CYVIRTUALSCREEN).max(2) as i64) };
        // Windows maps back with (n * size) >> 16; rounding up lands on exactly this pixel.
        let norm = |v: u16, size: i64| ((v as i64 * 65536 + size - 1) / size).min(65535) as i32;
        self.mouse(mask, MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK, norm(x, vw), norm(y, vh));
    }

    /// Move by (dx, dy) like a real mouse (a game that hides the pointer reads only how far it
    /// moved, and keeps pulling it back to the middle), with the buttons in `mask`.
    pub(crate) fn pointer_relative(&mut self, mask: u8, dx: i16, dy: i16) {
        let flags = if dx != 0 || dy != 0 { MOUSEEVENTF_MOVE } else { 0 };
        self.mouse(mask, flags, dx as i32, dy as i32);
    }

    fn mouse(&mut self, mask: u8, mut flags: MOUSE_EVENT_FLAGS, dx: i32, dy: i32) {
        if self.view_only {
            return;
        }
        let mut i: INPUT = unsafe { std::mem::zeroed() };
        i.r#type = INPUT_MOUSE;
        let mut data: i32 = 0;
        let changed = mask ^ self.buttons;
        if changed & mask & 7 != 0 {
            self.hangul.reset(); // a click moves the text cursor
        }
        let press = |bit: u8| changed & bit != 0 && mask & bit != 0;
        let lift = |bit: u8| changed & bit != 0 && mask & bit == 0;
        // SendInput presses the physical buttons, which Windows swaps for a left-handed mouse;
        // the viewer already means the click its own settings made of them.
        if changed & 5 != 0 && self.buttons & 5 == 0 {
            self.swapped = swapped_buttons();
        }
        let (left, right) = if self.swapped { (4, 1) } else { (1, 4) };
        if press(left) { flags |= MOUSEEVENTF_LEFTDOWN; }
        if lift(left) { flags |= MOUSEEVENTF_LEFTUP; }
        if press(2) { flags |= MOUSEEVENTF_MIDDLEDOWN; }
        if lift(2) { flags |= MOUSEEVENTF_MIDDLEUP; }
        if press(right) { flags |= MOUSEEVENTF_RIGHTDOWN; }
        if lift(right) { flags |= MOUSEEVENTF_RIGHTUP; }
        if press(8) { flags |= MOUSEEVENTF_WHEEL; data = 120; }
        if press(16) { flags |= MOUSEEVENTF_WHEEL; data = -120; }
        if press(32) { flags |= MOUSEEVENTF_HWHEEL; data = -120; }
        if press(64) { flags |= MOUSEEVENTF_HWHEEL; data = 120; }
        self.buttons = mask;
        if flags == 0 {
            return;
        }
        i.Anonymous.mi = MOUSEINPUT {
            dx,
            dy,
            mouseData: data as u32,
            dwFlags: flags,
            time: 0,
            dwExtraInfo: 0,
        };
        send(&[i]);
    }

    pub(crate) fn release_all(&mut self) {
        for (_, p) in self.down.drain() {
            Self::release(p);
        }
        if self.buttons & 7 != 0 {
            // Where the pointer is: moved to a corner first, what was being dragged landed there.
            self.pointer_relative(0, 0, 0);
        }
    }
}

// ---------------------------------------------------------------- clipboard

const CF_UNICODETEXT: u32 = 13;

/// Opens the clipboard, which only one program can have open at a time: a clipboard manager or
/// Office often looks at a copy just as we do, so a refusal is tried again, 10 ms apart.
pub(crate) unsafe fn open_clipboard(h: HWND, tries: u32) -> bool {
    for i in 0..tries {
        if i > 0 {
            std::thread::sleep(Duration::from_millis(10));
        }
        if OpenClipboard(h) != 0 {
            return true;
        }
    }
    false
}

pub(crate) fn clipboard_get() -> Result<Option<String>, crate::server::ClipBusy> {
    unsafe {
        // (Few tries: the pump that asks also sends the picture, and it asks again.)
        if !open_clipboard(null_mut(), 3) {
            return Err(crate::server::ClipBusy);
        }
        let mut out = None;
        let mem = GetClipboardData(CF_UNICODETEXT);
        if !mem.is_null() {
            let p = GlobalLock(mem as _) as *const u16;
            if !p.is_null() {
                let mut n = 0;
                while *p.add(n) != 0 {
                    n += 1;
                }
                out = Some(String::from_utf16_lossy(std::slice::from_raw_parts(p, n)));
                GlobalUnlock(mem as _);
            }
        }
        CloseClipboard();
        Ok(out.filter(|s| !s.is_empty()))
    }
}

pub(crate) fn clipboard_set(text: &str) {
    let t = text.replace("\r\n", "\n").replace('\n', "\r\n");
    let w: Vec<u16> = t.encode_utf16().chain(Some(0)).collect();
    unsafe {
        if !open_clipboard(null_mut(), 20) {
            crate::log!("clipboard: another program has it open; the viewer's text wasn't put there");
            return;
        }
        EmptyClipboard();
        let mem = GlobalAlloc(GMEM_MOVEABLE, w.len() * 2);
        if !mem.is_null() {
            let p = GlobalLock(mem) as *mut u16;
            std::ptr::copy_nonoverlapping(w.as_ptr(), p, w.len());
            GlobalUnlock(mem);
            SetClipboardData(CF_UNICODETEXT, mem as _);
        }
        CloseClipboard();
    }
}


#[cfg(test)]
mod tests {
    use super::*;

    fn sent(f: impl FnOnce()) -> Vec<(u16, u32)> {
        SENT.with(|s| s.borrow_mut().clear());
        f();
        SENT.with(|s| s.take())
    }

    /// A left click is one on a PC set to a left-handed mouse too, and what was pressed is
    /// what's let go when the setting changes in between.
    #[test]
    fn a_left_click_stays_one_with_swapped_buttons() {
        let mut i = Input::new(false, false);
        let mut flags = |mask: u8| sent(|| i.mouse(mask, 0, 0, 0)).iter().map(|s| s.1).collect::<Vec<_>>();
        assert_eq!([flags(1), flags(0)], [[MOUSEEVENTF_LEFTDOWN], [MOUSEEVENTF_LEFTUP]]);
        SWAPPED.set(true);
        assert_eq!([flags(1), flags(0)], [[MOUSEEVENTF_RIGHTDOWN], [MOUSEEVENTF_RIGHTUP]]);
        assert_eq!([flags(4), flags(5)], [[MOUSEEVENTF_LEFTDOWN], [MOUSEEVENTF_RIGHTDOWN]]);
        SWAPPED.set(false);
        assert_eq!(flags(0), [MOUSEEVENTF_LEFTUP | MOUSEEVENTF_RIGHTUP]);
        assert_eq!(flags(1), [MOUSEEVENTF_LEFTDOWN]);
    }

    /// No memory for the picture is no picture for now, not the end of the app.
    #[test]
    fn a_picture_too_large_for_memory_is_survived() {
        let mut c = Capture::new();
        c.fit_to(0, 0, 100_000, 100_000);
        assert!(c.bits.is_null() && (c.w, c.h) == (1, 1));
        c.fit();
        assert!(!c.bits.is_null(), "tried again");
    }

    /// With 한 on, the viewer's letters, marks and spaces go in as keys, for the PC's input
    /// method to compose; otherwise (and for anything else) as the characters they are.
    #[test]
    fn a_composing_korean_input_method_gets_keys() {
        let up = KEYEVENTF_KEYUP;
        let mut i = Input::new(false, false);
        let tap = |i: &mut Input, sym: u32| sent(|| { i.key(true, sym); i.key(false, sym) });
        assert_eq!(tap(&mut i, 'g' as u32), [(0, KEYEVENTF_UNICODE), (0, KEYEVENTF_UNICODE | up)]);
        HANGUL_ON.with(|on| on.set(true));
        assert_eq!(tap(&mut i, 'g' as u32), [(VK_G, 0), (VK_G, up)]);
        assert_eq!(tap(&mut i, ' ' as u32), [(VK_SPACE, 0), (VK_SPACE, up)]);
        assert_eq!(tap(&mut i, '1' as u32), [(VK_1, 0), (VK_1, up)]);
        // 'R' without Shift is Caps Lock's (ㄱ); with it, ㄲ.
        assert_eq!(tap(&mut i, 'R' as u32), [(VK_R, 0), (VK_R, up)]);
        // A mark the viewer's layout has without Shift, or with it.
        assert_eq!(tap(&mut i, '?' as u32), [(VK_LSHIFT, 0), (VK_OEM_2, 0), (VK_LSHIFT, up), (VK_OEM_2, up)]);
        sent(|| i.key(true, 0xffe1));
        assert_eq!(tap(&mut i, 'R' as u32), [(VK_R, 0), (VK_R, up)]);
        assert_eq!(tap(&mut i, '?' as u32), [(VK_OEM_2, 0), (VK_OEM_2, up)]);
        assert_eq!(tap(&mut i, '1' as u32), [(VK_LSHIFT, up), (VK_1, 0), (VK_LSHIFT, 0), (VK_1, up)]);
        sent(|| i.key(false, 0xffe1));
        // Not on a Korean keyboard: still a character.
        assert_eq!(tap(&mut i, 0xe9), [(0, KEYEVENTF_UNICODE), (0, KEYEVENTF_UNICODE | up)]);
        HANGUL_ON.with(|on| on.set(false));
        assert_eq!(tap(&mut i, 'g' as u32), [(0, KEYEVENTF_UNICODE), (0, KEYEVENTF_UNICODE | up)]);
        // The 한/영 and 한자 keys themselves.
        assert_eq!(tap(&mut i, crate::keys::XK_HANGUL), [(VK_HANGUL, 0), (VK_HANGUL, up)]);
        assert_eq!(tap(&mut i, crate::keys::XK_HANJA), [(VK_HANJA, 0), (VK_HANJA, up)]);
    }

    /// The question about a viewer closes by itself, as a no, once it's over.
    #[test]
    fn a_question_is_taken_back() {
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let start = Instant::now();
            let yes = ask_user(&"192.0.2.1:5900".parse().unwrap(), move || start.elapsed() > Duration::from_millis(500));
            let _ = tx.send((yes, start.elapsed()));
        });
        let (yes, took) = rx.recv_timeout(Duration::from_secs(20)).expect("the question stayed on the screen");
        assert!(!yes && took > Duration::from_millis(500), "it was never shown: {took:?}");
    }

    /// While another program has the clipboard open it can't be read (and says so); one that
    /// lets go soon is waited for. (Nothing is written: other tests watch for changes.)
    #[test]
    fn a_clipboard_open_elsewhere_is_waited_for() {
        let hold = |ms: u64| {
            let (tx, rx) = std::sync::mpsc::channel();
            let t = std::thread::spawn(move || unsafe {
                // (With a window, as a program has: two openers without one don't exclude each other.)
                let class = crate::ui::wide("STATIC");
                let h = CreateWindowExW(0, class.as_ptr(), null_mut(), 0, 0, 0, 0, 0, HWND_MESSAGE, null_mut(), null_mut(), null_mut());
                assert!(!h.is_null() && open_clipboard(h, 100));
                tx.send(()).unwrap();
                std::thread::sleep(Duration::from_millis(ms));
                CloseClipboard();
                DestroyWindow(h);
            });
            rx.recv().unwrap();
            t
        };
        let t = hold(500);
        assert_eq!(clipboard_get(), Err(crate::server::ClipBusy));
        t.join().unwrap();
        let t = hold(50);
        unsafe {
            assert!(open_clipboard(null_mut(), 100));
            CloseClipboard();
        }
        t.join().unwrap();
    }

    /// Keys a viewer sends by their X11 number press the Windows key they stand for, never the
    /// character that happens to have that number.
    #[test]
    fn function_keysyms_press_keys_not_characters() {
        let mut i = Input::new(true, false);
        for (sym, vk) in [(0xff7e, VK_LMENU), (0xff31, VK_HANGUL), (0xff34, VK_HANJA), (0xff95, VK_HOME), (0xff9f, VK_DELETE), (0xff9d, VK_CLEAR)] {
            assert_eq!(sent(|| { i.key(true, sym); i.key(false, sym) }), [(vk, 0), (vk, KEYEVENTF_KEYUP)], "{sym:#x}");
        }
        for sym in [0xfe03, 0xfe20, 0xff20, 0xffbd] {
            assert!(sent(|| { i.key(true, sym); i.key(false, sym) }).is_empty(), "{sym:#x}");
        }
        assert_eq!(sent(|| i.key(true, 0x0100_ff31)), [(0, KEYEVENTF_UNICODE)], "a real 'Ｑ' is still typed");
    }

    /// ⌘ is Ctrl when set so; the Windows key a viewer names itself always is the Windows key
    /// (⊞D shows the desktop, Ctrl+D deletes a file).
    #[test]
    fn the_windows_key_is_not_command() {
        for (cmd_as_ctrl, command) in [(true, (VK_LCONTROL, 0)), (false, (VK_LWIN, KEYEVENTF_EXTENDEDKEY))] {
            let mut i = Input::new(cmd_as_ctrl, false);
            assert_eq!(sent(|| i.key(true, 0xffeb)), [command]);
            let mut i = Input::new(cmd_as_ctrl, false);
            assert_eq!(sent(|| { i.key(true, crate::enc::XK_WIN_L); i.key(true, 'd' as u32) }), [(VK_LWIN, KEYEVENTF_EXTENDEDKEY), (b'D' as u16, 0)]);
        }
    }

    /// A connection lost while dragging lets go where the pointer is.
    #[test]
    fn a_lost_drag_is_dropped_in_place() {
        let mut i = Input::new(true, false);
        i.pointer(1, 300, 200);
        assert_eq!(sent(|| i.release_all()), [(0, MOUSEEVENTF_LEFTUP)]);
    }

    /// The system arrow and I-beam come out as shapes a viewer can draw: the arrow with
    /// opaque pixels at its hotspot, the I-beam dark with a light outline.
    #[test]
    fn system_cursors_become_shapes() {
        let arrow = cursor_shape(unsafe { LoadCursorW(null_mut(), IDC_ARROW) } as usize).expect("arrow");
        assert!(arrow.w >= 16 && arrow.h >= 16, "{}x{}", arrow.w, arrow.h);
        assert_eq!(arrow.px.len(), arrow.w as usize * arrow.h as usize);
        let at = |c: &crate::enc::Cursor, x: u16, y: u16| c.px[y as usize * c.w as usize + x as usize];
        assert!(at(&arrow, arrow.hx, arrow.hy) >> 24 >= 0x80, "arrow tip is opaque");
        assert!(arrow.px.iter().any(|p| p >> 24 == 0), "arrow has a transparent background");
        let beam = cursor_shape(unsafe { LoadCursorW(null_mut(), IDC_IBEAM) } as usize).expect("I-beam");
        // (Inverting or not depends on the cursor scheme: either way it's dark, edged light.)
        let lum = |p: u32| ((p >> 16 & 0xff) + (p >> 8 & 0xff) + (p & 0xff)) / 3;
        assert!(beam.px.iter().any(|&p| p >> 24 >= 0x80 && lum(p) < 0x40), "I-beam has dark pixels");
        assert!(beam.px.iter().any(|&p| p >> 24 >= 0x80 && lum(p) > 0xc0), "and a light edge");
        assert_eq!(cursor_shape(0), Some(crate::enc::Cursor::hidden()));
    }
}
