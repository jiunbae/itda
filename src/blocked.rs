//! When Windows keeps this PC's screen from us: it's locked, a permission prompt (UAC) or
//! another secure screen is up, or the session isn't on any screen (a Remote Desktop session
//! left behind, another user switched to). Captures then give the last picture or a black one,
//! and input goes nowhere, so viewers get a picture that says why instead. Nothing here looks
//! at those screens; it only notices that they're up.

use std::ptr::null_mut;
use windows_sys::Win32::Foundation::RECT;
use windows_sys::Win32::Graphics::Gdi::*;
use windows_sys::Win32::System::RemoteDesktop::*;
use windows_sys::Win32::System::StationsAndDesktops::*;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Why {
    Locked,
    /// A permission prompt, or another program's own desktop.
    Secure,
    /// The session is on no screen.
    Away,
}

impl Why {
    fn text(self) -> &'static str {
        match self {
            Why::Locked => tr!("pcshare.locked"),
            Why::Secure => tr!("pcshare.secure"),
            Why::Away => tr!("pcshare.away"),
        }
    }
}

/// What the session's state means; `desktop`: the name of the desktop that has the input, None
/// if we may not open it (Windows' own secure one).
fn why(connected: bool, locked: bool, desktop: Option<&str>) -> Option<Why> {
    match desktop {
        _ if !connected => Some(Why::Away),
        Some(d) if d.eq_ignore_ascii_case("Default") => None,
        _ if locked => Some(Why::Locked),
        _ => Some(Why::Secure),
    }
}

/// Why this PC's screen can't be shown now (None: it can).
pub(crate) fn now() -> Option<Why> {
    let (connected, locked) = session();
    why(connected, locked, input_desktop().as_deref())
}

/// Whether our session is on a screen, and whether it's locked. What Windows doesn't tell
/// counts as an ordinary session.
fn session() -> (bool, bool) {
    unsafe {
        let (mut buf, mut len) = (null_mut(), 0u32);
        if WTSQuerySessionInformationW(WTS_CURRENT_SERVER_HANDLE, WTS_CURRENT_SESSION, WTSSessionInfoEx, &mut buf, &mut len) == 0 || buf.is_null() {
            return (true, false);
        }
        let mut state = (true, false);
        if len as usize >= size_of::<WTSINFOEXW>() {
            let info = std::ptr::read_unaligned(buf as *const WTSINFOEXW);
            if info.Level == 1 {
                let s = info.Data.WTSInfoExLevel1;
                state = (s.SessionState != WTSDisconnected, s.SessionFlags as u32 == WTS_SESSIONSTATE_LOCK);
            }
        }
        WTSFreeMemory(buf as _);
        state
    }
}

/// The name of the desktop that has the input.
fn input_desktop() -> Option<String> {
    const DESKTOP_READOBJECTS: u32 = 1;
    unsafe {
        let d = OpenInputDesktop(0, 0, DESKTOP_READOBJECTS);
        if d.is_null() {
            return None;
        }
        let mut name = [0u16; 64];
        let mut len = 0;
        let ok = GetUserObjectInformationW(d as _, UOI_NAME, name.as_mut_ptr() as _, size_of_val(&name) as u32, &mut len) != 0;
        CloseDesktop(d);
        let end = name.iter().position(|&c| c == 0).unwrap_or(name.len());
        ok.then(|| String::from_utf16_lossy(&name[..end]))
    }
}

/// Draws the notice over the whole w×h picture of `dc`, once on each of `screens` (left, top,
/// right, bottom in the picture), so that a viewer showing only one of them has it too.
pub(crate) fn draw(dc: HDC, w: i32, h: i32, screens: &[[i32; 4]], why: Why) {
    let whole = [[0, 0, w, h]];
    let text = crate::ui::wide(why.text());
    let face = crate::ui::wide("Segoe UI");
    unsafe {
        let ground = CreateSolidBrush(0x0028_2420);
        FillRect(dc, &RECT { left: 0, top: 0, right: w, bottom: h }, ground);
        DeleteObject(ground);
        SetBkMode(dc, TRANSPARENT as _);
        SetTextColor(dc, 0x00f0_f0f0);
        for &[l, t, r, b] in if screens.is_empty() { &whole[..] } else { screens } {
            let size = ((b - t) / 28).clamp(16, 64);
            let font = CreateFontW(-size, 0, 0, 0, FW_NORMAL as i32, 0, 0, 0, DEFAULT_CHARSET as _, 0, 0, CLEARTYPE_QUALITY as _, 0, face.as_ptr());
            let old = SelectObject(dc, font);
            let side = (r - l) / 10;
            let mut area = RECT { left: l + side, top: t, right: r - side, bottom: b };
            let how = DT_CENTER | DT_WORDBREAK | DT_NOPREFIX;
            let mut fit = area;
            DrawTextW(dc, text.as_ptr(), -1, &mut fit, how | DT_CALCRECT);
            area.top = t + ((b - t) - (fit.bottom - fit.top)).max(0) / 2;
            DrawTextW(dc, text.as_ptr(), -1, &mut area, how);
            SelectObject(dc, old);
            DeleteObject(font);
        }
        GdiFlush();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn why_the_screen_is_kept_from_us() {
        assert_eq!(why(true, false, Some("Default")), None);
        assert_eq!(why(true, true, None), Some(Why::Locked));
        assert_eq!(why(true, false, None), Some(Why::Secure), "a permission prompt");
        assert_eq!(why(true, false, Some("Other")), Some(Why::Secure), "a program's own desktop");
        assert_eq!(why(false, true, None), Some(Why::Away));
        assert_eq!(why(false, false, Some("Default")), Some(Why::Away), "a session left behind");
        // Locking shows its desktop a little later than the flag: the screen still shows.
        assert_eq!(why(true, true, Some("Default")), None);
    }

    /// Each screen gets the notice, in the middle, over whatever was there.
    #[test]
    fn the_notice_is_on_every_screen() {
        let (w, h) = (1600i32, 600i32);
        unsafe {
            let dc = CreateCompatibleDC(null_mut());
            let mut bits = null_mut();
            let bmp = CreateDIBSection(dc, &crate::fb::dib_info(w, h), DIB_RGB_COLORS, &mut bits, null_mut(), 0);
            assert!(!bmp.is_null() && !bits.is_null());
            let old = SelectObject(dc, bmp);
            let px = std::slice::from_raw_parts_mut(bits as *mut u32, (w * h) as usize);
            for why in [Why::Locked, Why::Secure, Why::Away] {
                px.fill(0x0012_3456);
                draw(dc, w, h, &[[0, 0, 800, 600], [800, 0, 1600, 600]], why);
                let at = |x: i32, y: i32| px[(y * w + x) as usize] & 0x00ff_ffff;
                let ground = at(0, 0);
                assert!(px.iter().all(|p| p & 0x00ff_ffff != 0x0012_3456), "the old picture shows through");
                for l in [0, 800] {
                    let lit = |y0: i32, y1: i32| (y0..y1).flat_map(|y| (l..l + 800).map(move |x| (x, y))).filter(|&(x, y)| at(x, y) != ground).count();
                    assert!(lit(200, 400) > 200, "{why:?}: no text on the screen at {l}");
                    assert_eq!(lit(0, 100) + lit(500, 600), 0, "{why:?}: text off the middle at {l}");
                }
            }
            SelectObject(dc, old);
            DeleteObject(bmp);
            DeleteDC(dc);
        }
    }
}
