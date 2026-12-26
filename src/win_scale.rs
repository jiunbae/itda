//! Windows changes under a window: it reached a screen of another scale, or the screen itself
//! changed its scale or resolution (settings, a dock, a Remote Desktop session taken up from
//! another PC). Shared by the home, file and session windows.

use windows_sys::Win32::Foundation::*;
use windows_sys::Win32::Graphics::Gdi::{GetMonitorInfoW, MonitorFromWindow, MONITORINFO, MONITOR_DEFAULTTONEAREST};
use windows_sys::Win32::UI::WindowsAndMessaging::*;

thread_local! {
    /// The window being dragged, and whether it reached a screen of another scale meanwhile.
    static MOVING: std::cell::Cell<(isize, bool)> = const { std::cell::Cell::new((0, false)) };
}

/// WM_DPICHANGED, WM_DISPLAYCHANGE, WM_ENTERSIZEMOVE and WM_EXITSIZEMOVE. `full`: the window is
/// in full screen, so it covers its screen whatever size Windows suggests.
pub unsafe fn on_message(h: HWND, m: u32, lp: LPARAM, full: bool) {
    match m {
        WM_DPICHANGED | WM_DISPLAYCHANGE if full => cover_screen(h),
        WM_DPICHANGED => {
            let r = &*(lp as *const RECT);
            SetWindowPos(h, std::ptr::null_mut(), r.left, r.top, r.right - r.left, r.bottom - r.top, SWP_NOZORDER | SWP_NOACTIVATE);
            if MOVING.get().0 == h as isize {
                MOVING.set((h as isize, true));
            } else {
                fit_work_area(h);
            }
        }
        WM_ENTERSIZEMOVE => MOVING.set((h as isize, false)),
        WM_EXITSIZEMOVE => {
            if MOVING.replace((0, false)) == (h as isize, true) {
                fit_work_area(h);
            }
        }
        _ => {}
    }
}

unsafe fn screen(h: HWND) -> Option<MONITORINFO> {
    let mut mi: MONITORINFO = std::mem::zeroed();
    mi.cbSize = size_of::<MONITORINFO>() as u32;
    (GetMonitorInfoW(MonitorFromWindow(h, MONITOR_DEFAULTTONEAREST), &mut mi) != 0).then_some(mi)
}

/// A full-screen window takes the whole of the screen it is on. A minimized one does when it
/// comes back (WM_SIZE).
pub unsafe fn cover_screen(h: HWND) {
    let mut was: RECT = std::mem::zeroed();
    let Some(mi) = screen(h) else { return };
    if IsIconic(h) != 0 || GetWindowRect(h, &mut was) == 0 {
        return;
    }
    let r = mi.rcMonitor;
    if (was.left, was.top, was.right, was.bottom) != (r.left, r.top, r.right, r.bottom) {
        SetWindowPos(h, std::ptr::null_mut(), r.left, r.top, r.right - r.left, r.bottom - r.top, SWP_NOZORDER | SWP_NOACTIVATE);
    }
}

/// A window that became larger than its screen (a scale of 200% doubles it) fills the work area
/// instead, so its lower and right parts can be reached. While it is dragged it keeps the size
/// Windows gives it: another one could send it back to the first screen's scale.
pub unsafe fn fit_work_area(h: HWND) {
    let mut r: RECT = std::mem::zeroed();
    let Some(mi) = screen(h) else { return };
    if IsZoomed(h) != 0 || IsIconic(h) != 0 || GetWindowRect(h, &mut r) == 0 {
        return;
    }
    let was = (r.left, r.right - r.left, r.top, r.bottom - r.top);
    let (x, w) = fit_axis(was.0, was.1, mi.rcWork.left, mi.rcWork.right);
    let (y, hh) = fit_axis(was.2, was.3, mi.rcWork.top, mi.rcWork.bottom);
    if (x, w, y, hh) != was {
        SetWindowPos(h, std::ptr::null_mut(), x, y, w, hh, SWP_NOZORDER | SWP_NOACTIVATE);
    }
}

/// Start and length on one axis of the work area `lo..hi`; what fits stays where it is.
fn fit_axis(at: i32, len: i32, lo: i32, hi: i32) -> (i32, i32) {
    if len > hi - lo { (lo, hi - lo) } else { (at, len) }
}

#[cfg(test)]
#[test]
fn a_window_too_large_for_its_new_screen_fills_it() {
    assert_eq!(fit_axis(-300, 2160, 0, 1920), (0, 1920)); // 1080 at 100%, now at 200%
    assert_eq!(fit_axis(-2200, 2160, -1920, 0), (-1920, 1920)); // a screen on the left
    assert_eq!(fit_axis(1500, 1080, 0, 1920), (1500, 1080)); // half off by hand: left alone
    assert_eq!(fit_axis(0, 1920, 0, 1920), (0, 1920));
}

/// A real window, sent what Windows sends when the screen changes under it.
#[cfg(test)]
#[test]
fn a_full_screen_window_covers_its_screen_after_a_change() {
    use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
    thread_local! { static FULL: std::cell::Cell<bool> = const { std::cell::Cell::new(false) }; }
    unsafe extern "system" fn proc(h: HWND, m: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
        match m {
            WM_DPICHANGED | WM_DISPLAYCHANGE | WM_ENTERSIZEMOVE | WM_EXITSIZEMOVE => on_message(h, m, lp, FULL.get()),
            _ => return DefWindowProcW(h, m, wp, lp),
        }
        0
    }
    unsafe {
        let cls: Vec<u16> = "itda_win_scale_test\0".encode_utf16().collect();
        let wc = WNDCLASSEXW { cbSize: size_of::<WNDCLASSEXW>() as u32, lpfnWndProc: Some(proc), hInstance: GetModuleHandleW(std::ptr::null()), lpszClassName: cls.as_ptr(), ..std::mem::zeroed() };
        assert_ne!(RegisterClassExW(&wc), 0);
        let h = CreateWindowExW(0, cls.as_ptr(), cls.as_ptr(), WS_POPUP, 0, 0, 300, 200, std::ptr::null_mut(), std::ptr::null_mut(), wc.hInstance, std::ptr::null());
        assert!(!h.is_null());
        let place = || { let mut r: RECT = std::mem::zeroed(); GetWindowRect(h, &mut r); (r.left, r.top, r.right, r.bottom) };
        let of = |r: RECT| (r.left, r.top, r.right, r.bottom);
        let mi = screen(h).unwrap();
        let (sw, sh) = (mi.rcMonitor.right - mi.rcMonitor.left, mi.rcMonitor.bottom - mi.rcMonitor.top);
        let twice = RECT { left: mi.rcMonitor.left, top: mi.rcMonitor.top, right: mi.rcMonitor.left + 2 * sw, bottom: mi.rcMonitor.top + 2 * sh };

        FULL.set(true);
        SendMessageW(h, WM_DPICHANGED, (192 << 16) | 192, &twice as *const _ as LPARAM);
        assert_eq!(place(), of(mi.rcMonitor), "the scale went up");
        // The screen had another resolution when the window covered it.
        for (w, hh) in [(sw / 2, sh / 2), (sw * 2, sh * 2)] {
            SetWindowPos(h, std::ptr::null_mut(), mi.rcMonitor.left, mi.rcMonitor.top, w, hh, SWP_NOZORDER | SWP_NOACTIVATE);
            SendMessageW(h, WM_DISPLAYCHANGE, 32, 0);
            assert_eq!(place(), of(mi.rcMonitor), "the resolution changed from {w}x{hh}");
        }

        FULL.set(false);
        SetWindowPos(h, std::ptr::null_mut(), mi.rcWork.left + 30, mi.rcWork.top + 20, 300, 200, SWP_NOZORDER | SWP_NOACTIVATE);
        let was = place();
        SendMessageW(h, WM_DISPLAYCHANGE, 32, 0);
        assert_eq!(place(), was, "an ordinary window keeps its size");
        SendMessageW(h, WM_DPICHANGED, (192 << 16) | 192, &twice as *const _ as LPARAM);
        assert_eq!(place(), of(mi.rcWork), "and stays within the work area");
        DestroyWindow(h);
    }
}
