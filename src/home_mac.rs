//! macOS side of the home: the WKWebView window (tao + wry), the menu bar, notifications,
//! and each connection in its own window over the web viewer (the gateway's local listener
//! logs in with the saved password; noVNC shows the screen).

use super::{drain, home, is_dark, send, Event, QUEUE};
use crate::store::{self, Host, HostOpts, Settings};
use muda::accelerator::{Accelerator, Code, Modifiers};
use muda::{AboutMetadata, CheckMenuItem, Menu, MenuEvent, MenuItem, PredefinedMenuItem, Submenu};
use serde_json::{json, Value};
use std::borrow::Cow;
use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::process::Command;
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use tao::dpi::{LogicalSize, PhysicalSize};
use tao::event::{Event as TaoEvent, WindowEvent};
use tao::event_loop::{ControlFlow, EventLoopBuilder, EventLoopProxy, EventLoopWindowTarget};
use tao::platform::macos::WindowBuilderExtMacOS;
use tao::window::{Fullscreen, Theme, Window, WindowBuilder, WindowId};
use wry::{http, WebView, WebViewBuilder, WebViewBuilderExtMacos, WebViewExtMacOS};

#[path = "files_mac.rs"]
mod native_files;
#[path = "permissions_mac.rs"]
mod permission_guide;
pub fn permission_helper(permission: Option<&str>) { permission_guide::show(permission); }
pub(super) fn native_file_copy(v: Value) {native_files::copy(v);}
pub(super) fn native_file_paste(v: Value) {native_files::paste(v);}
pub(super) fn native_file_copy_ready(v: &mut Value) { native_files::finish_copy(v); }
pub(super) fn native_file_drag_done(v: &Value) { native_files::drag_done(v); }
pub(super) fn native_file_promise_done(v: &Value) { native_files::promise_done(v); }

pub const PLATFORM: &str = "mac";

#[derive(Clone)]
enum Wake {
    Drain,
    Menu(muda::MenuId),
    Permissions(Value),
    Quit,
    /// This Mac's pasteboard changed (checked while a connection window is in front).
    Pasteboard,
    SshClipboard { id: String, token: Arc<()>, text: String },
}

static PROXY: OnceLock<Mutex<EventLoopProxy<Wake>>> = OnceLock::new();
/// Without a window loop (the test bridge), the UI thread waits here instead.
static HEADLESS: (Mutex<bool>, Condvar) = (Mutex::new(false), Condvar::new());

/// End the app the normal way (views released before thread-local teardown).
pub fn quit() {
    if let Some(p) = PROXY.get() { let _ = p.lock().unwrap().send_event(Wake::Quit); }
}

pub fn wake() {
    match PROXY.get() {
        Some(p) => {
            let _ = p.lock().unwrap().send_event(Wake::Drain);
        }
        None => {
            *HEADLESS.0.lock().unwrap() = true;
            HEADLESS.1.notify_all();
        }
    }
}

struct Pane {
    // WebKit must release its native view before Tao closes the containing NSWindow.
    view: WebView,
    window: Window,
}

impl Drop for Pane {
    fn drop(&mut self) {
        // Wry can retain the native WKWebView after detaching it. Stop its decoder/RAF
        // explicitly rather than relying on WebKit garbage collection of opener links.
        let _=self.view.evaluate_script("window.ItdaMirrorStop?.();window.ItdaMonitorOwner?.shutdown?.()");
    }
}
thread_local! {
    static HOME_PANE: RefCell<Option<Pane>> = const { RefCell::new(None) };
    /// Connection windows by connection id.
    static FILE_PANES: RefCell<HashMap<String, Pane>> = RefCell::new(HashMap::new());
    static FILE_PAGES: RefCell<std::collections::HashMap<String, String>> = RefCell::new(std::collections::HashMap::new());
    static FILE_HOSTS: RefCell<HashMap<String, String>> = RefCell::new(HashMap::new());
    static FILE_REQUESTS: RefCell<Vec<(String, bool, bool, Option<String>)>> = const { RefCell::new(Vec::new()) };
    static MONITOR_PANES: RefCell<HashMap<(String, u32), Pane>> = RefCell::new(HashMap::new());
    static MONITOR_AUTO_FULL: RefCell<HashSet<String>> = RefCell::new(HashSet::new());
    static HIDDEN_OWNERS: RefCell<HashSet<String>> = RefCell::new(HashSet::new());
    static MONITOR_CLOSE: RefCell<Vec<(String, Option<u32>)>> = const { RefCell::new(Vec::new()) };
    static MONITOR_FULL: RefCell<Vec<(String, u32)>> = const { RefCell::new(Vec::new()) };
    static SESSIONS: RefCell<HashMap<String, Pane>> = RefCell::new(HashMap::new());
    /// Windows to open (id, URL, title, options) and to close once the current event is handled.
    static TO_OPEN: RefCell<Vec<(String, String, String, HostOpts)>> = const { RefCell::new(Vec::new()) };
    static TO_CLOSE: RefCell<Vec<String>> = const { RefCell::new(Vec::new()) };
    /// Windows last seen in full screen.
    static WAS_FULL: RefCell<HashSet<WindowId>> = RefCell::new(HashSet::new());
    static TO_FULL: RefCell<Vec<String>> = const { RefCell::new(Vec::new()) };
    /// Open sessions with clipboard sharing enabled.
    static CLIP_SESSIONS: RefCell<HashMap<String, SessionClipboard>> = RefCell::new(HashMap::new());
    static CLIP_SEEN: RefCell<ClipSeen> = RefCell::new(ClipSeen::default());
}
/// The focused connection receives the local clipboard and may deliver SSH clipboard text.
static FRONT_SESSION: Mutex<Option<String>> = Mutex::new(None);

/// A connection: its window, opened and closed on the UI thread. Dropping it closes it.
pub struct Proc {
    id: String,
}

impl Drop for Proc {
    fn drop(&mut self) {
        crate::gateway::set_typed(&self.id, None);
        crate::gateway::close_local(&self.id);
        // A Proc still held by HOME at exit drops during thread-local teardown, when
        // TO_CLOSE may already be gone (`with` would panic): there is no window to close then.
        let _ = TO_CLOSE.try_with(|c| c.borrow_mut().push(self.id.clone()));
    }
}

fn output(cmd: &str, args: &[&str]) -> String {
    Command::new(cmd).args(args).output().map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string()).unwrap_or_default()
}

pub fn system_dark() -> bool {
    output("/usr/bin/defaults", &["read", "-g", "AppleInterfaceStyle"]).eq_ignore_ascii_case("dark")
}

pub fn apply_theme(dark: bool) {
    let system = home(|m| m.settings.theme == "system");
    with_home(|p| p.window.set_theme(if system { None } else if dark { Some(Theme::Dark) } else { Some(Theme::Light) }));
}

/// Macs have no Remote Desktop server.
pub fn rdp_enabled() -> bool {
    false
}

pub fn computer_name() -> String {
    static NAME: OnceLock<String> = OnceLock::new();
    NAME.get_or_init(|| output("/usr/sbin/scutil", &["--get", "ComputerName"])).clone()
}

/// The Bonjour name other devices reach this Mac by ("mac-mini.local").
pub fn local_name() -> String {
    let n = output("/usr/sbin/scutil", &["--get", "LocalHostName"]);
    if n.is_empty() { n } else { format!("{n}.local") }
}

fn with_home(f: impl FnOnce(&Pane)) {
    HOME_PANE.with(|h| {
        if let Some(p) = h.borrow().as_ref() {
            f(p);
        }
    });
}

pub fn file_windows() -> Vec<String> {
    FILE_HOSTS.with(|p| p.borrow().values().cloned().collect())
}

pub fn files_window(id: &str, close: bool) {
    FILE_REQUESTS.with(|q| q.borrow_mut().push((id.into(), close, false, None)));
    wake();
}

pub fn files_new_window(id: &str) { files_new_window_at(id, None); }
pub fn files_new_window_at(id: &str, path: Option<&str>) {
    FILE_REQUESTS.with(|q| q.borrow_mut().push((id.into(), false, true, path.map(str::to_string))));
    wake();
}
/// The main window is the one in front (a message there is seen without a notification).
pub fn home_focused() -> bool {
    HOME_PANE.with(|h| h.borrow().as_ref().is_some_and(|p| p.window.is_visible() && p.window.is_focused()))
}

/// A file window's title: its device, or the network page.
fn files_title(id: &str) -> String {
    home(|m| m.hosts.iter().find(|h| h.id == id).map(|h| tr!("app.files.windowTitle", name = h.label())).unwrap_or_else(|| tr!("app.files.networkTitle").into()))
}

/// Settings → Language changed: the menu bar and the file windows' titles follow (a connection
/// window's title is the device's own name; a monitor window keeps the title it opened with).
pub fn language_changed() {
    // (No menu bar without the window loop: the test bridge.)
    if PROXY.get().is_some() { set_menu(); }
    FILE_PANES.with(|p| for (window, pane) in p.borrow().iter() {
        let host = FILE_HOSTS.with(|h| h.borrow().get(window).cloned()).unwrap_or_default();
        pane.window.set_title(&files_title(&host));
    });
}

pub fn files_window_context(window: &str, id: &str, page: &str) {
    let title = files_title(id);
    let exists = FILE_PANES.with(|p| { if let Some(p) = p.borrow().get(window) { p.window.set_title(&title); true } else { false } });
    // A reloaded page has a new token: the old page is gone, so its transfers become the app's.
    if exists { if let Some(old) = FILE_PAGES.with(|p| p.borrow_mut().insert(window.into(), page.into())).filter(|old| old != page) { crate::files::release_page(&old); } FILE_HOSTS.with(|p| {p.borrow_mut().insert(window.into(), id.into());}); super::send_hosts(); }
}

pub fn eval(js: &str) {
    FILE_PANES.with(|all| { for p in all.borrow().values() { let _ = p.view.evaluate_script(js); } });
    with_home(|p| {
        let _ = p.view.evaluate_script(js);
    });
}

/// The zoom chosen in Settings, for the home and every file window.
pub fn apply_zoom(pct: u16) {
    let z = super::zoom_factor(pct);
    with_home(|p| {
        let _ = p.view.zoom(z);
    });
    FILE_PANES.with(|all| {
        for p in all.borrow().values() {
            let _ = p.view.zoom(z);
            p.window.set_min_inner_size(Some(files_min_size(z)));
        }
    });
}

/// A file window keeps room for its commands: enlarging the page leaves it fewer CSS px.
fn files_min_size(zoom: f64) -> LogicalSize<f64> {
    LogicalSize::new((480.0 * zoom).max(720.0), (320.0 * zoom).max(480.0))
}

/// Open a file, folder or link with its default app.
pub fn open(target: &str) {
    if let Ok(c) = Command::new("/usr/bin/open").arg(target).spawn() {
        crate::tunnel::reap_detached(c); // (not left a zombie)
    }
}

/// Build a password-free URL for Apple's separate Screen Sharing client.
fn apple_screen_sharing_url(address: &str, user: &str) -> Result<String, String> {
    let address = address.trim();
    let explicit_port = if let Some(rest) = address.strip_prefix('[') {
        let (_, suffix) = rest.split_once(']').ok_or_else(|| tr!("app.screenSharing.checkAddress").to_string())?;
        if suffix.is_empty() { None } else { Some(suffix.strip_prefix(':').ok_or_else(|| tr!("app.screenSharing.checkPort").to_string())?) }
    } else if address.matches(':').count() == 1 { address.rsplit_once(':').map(|(_, port)| port) } else { None };
    if explicit_port.is_some_and(|port| port.is_empty() || port.parse::<u16>().map_or(true, |p| p == 0)) {
        return Err(tr!("app.screenSharing.checkPort").into());
    }
    let (host, port) = crate::tunnel::split_host(address, 5900);
    if host.is_empty() || port == 0 || !host.bytes().all(|c| c.is_ascii_alphanumeric() || b".-_:%".contains(&c)) {
        return Err(tr!("app.screenSharing.checkAddress").into());
    }
    let host = if host.contains(':') {
        let (ip, zone) = host.split_once('%').map_or((host.as_str(), None), |(ip, zone)| (ip, Some(zone)));
        if ip.parse::<std::net::Ipv6Addr>().is_err() || zone.is_some_and(|z| z.is_empty() || !z.bytes().all(|c| c.is_ascii_alphanumeric() || b"_-".contains(&c))) {
            return Err(tr!("app.screenSharing.checkIpv6").into());
        }
        format!("[{}]", host.replace('%', "%25"))
    } else {
        if host.contains('%') { return Err(tr!("app.screenSharing.checkAddress").into()); }
        host
    };
    let user: String = user.bytes().map(|c| if c.is_ascii_alphanumeric() || b"-._~".contains(&c) { (c as char).to_string() } else { format!("%{c:02X}") }).collect();
    Ok(format!("vnc://{}{}:{port}", if user.is_empty() { String::new() } else { format!("{user}@") }, host))
}
fn apple_screen_sharing(id: &str) {
    let target = home(|m| {
        let h = m.hosts.iter().find(|h| h.id == id && matches!(h.os.as_str(), "mac" | "macos") && !h.is_rdp())
            .ok_or_else(|| tr!("app.screenSharing.chooseMac").to_string())?;
        let user = m.accounts.iter().find(|a| !h.account.is_empty() && a.id == h.account).map_or(h.user.as_str(), |a| a.user.as_str());
        apple_screen_sharing_url(&h.host, user)
    });
    let id = id.to_string();
    std::thread::spawn(move || {
        let result = target.and_then(|url| Command::new("/usr/bin/open").args(["-b", "com.apple.ScreenSharing", &url]).status()
            .map_err(|e| tr!("app.screenSharing.openFailedError", error = e))
            .and_then(|status| if status.success() { Ok(()) } else { Err(tr!("app.screenSharing.openFailed").into()) }));
        super::post(Event::Page(json!({"type":"apple_screen_sharing_result","id":id,"ok":result.is_ok(),"error":result.err()})));
    });
}

pub fn minimize() {
    with_home(|p| p.window.set_minimized(true));
}

pub fn show_home() {
    with_home(|p| {
        p.window.set_visible(true);
        p.window.set_minimized(false);
        p.window.set_focus();
    });
}

pub fn screenshots_dir() -> std::path::PathBuf {
    std::env::var_os("HOME").map(std::path::PathBuf::from).unwrap_or_default().join("Pictures").join(crate::APP)
}

/// AppleScript string literal.
fn as_str(s: &str) -> String {
    format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\\\""))
}

pub fn notify(title: &str, text: &str) {
    let script = format!("display notification {} with title {}", as_str(text), as_str(title));
    if let Ok(c) = Command::new("/usr/bin/osascript").args(["-e", &script]).spawn() {
        crate::tunnel::reap_detached(c);
    }
}

/// The system "choose file" dialog for an SSH private key, starting in ~/.ssh.
pub fn pick_file(field: String) {
    std::thread::spawn(move || {
        let ssh = std::env::var("HOME").map(|h| format!("{h}/.ssh")).unwrap_or_default();
        let at = if std::path::Path::new(&ssh).is_dir() { format!(" default location (POSIX file {})", as_str(&ssh)) } else { String::new() };
        let script = format!("POSIX path of (choose file with prompt {}{at} with invisibles)", as_str(tr!("app.pickKey.title")));
        let path = output("/usr/bin/osascript", &["-e", &script]);
        if !path.is_empty() {
            super::post(Event::Page(json!({"type": "picked", "field": field, "path": path})));
        }
    });
}

// ---------------------------------------------------------------- connection windows

/// (High-performance sharing: the gateway reaches it for the connection that has it on.)
pub fn spawn_session(host: &Host, _login: &store::Login, pass: String, _settings: &Settings, _hp: Option<&Host>) -> Result<Proc, String> {
    crate::gateway::set_typed(&host.id, Some(pass));
    let url = crate::gateway::local_url(&host.id).map_err(|e| e.to_string())?;
    TO_OPEN.with(|o| o.borrow_mut().push((host.id.clone(), url, host.label().to_string(), host.opts)));
    wake();
    Ok(Proc { id: host.id.clone() })
}

pub fn session_connected(p: &mut Proc, v: &Value, label: &str) {
    let name = v["name"].as_str().unwrap_or("");
    let (w, h) = (v["w"].as_f64().unwrap_or(0.0), v["h"].as_f64().unwrap_or(0.0));
    SESSIONS.with(|s| {
        let s = s.borrow();
        let Some(pane) = s.get(&p.id) else { return };
        pane.window.set_title(&if name.is_empty() || name == label { label.to_string() } else { format!("{label} — {name}") });
        // Size the window to the remote screen, within most of this one.
        if let (Some(mon), true) = (pane.window.current_monitor(), w > 0.0 && h > 0.0) {
            let scale = mon.scale_factor();
            let PhysicalSize { width, height } = mon.size();
            let (sw, sh) = (width as f64 / scale * 0.9, height as f64 / scale * 0.85);
            let k = (sw / w).min(sh / h).min(1.0);
            if !pane.window.is_maximized() {
                pane.window.set_inner_size(LogicalSize::new((w * k).max(480.0), (h * k).max(320.0)));
            }
        }
    });
}

pub fn stop_session(p: &mut Proc) {
    TO_CLOSE.with(|c| c.borrow_mut().push(p.id.clone()));
    wake();
}

pub fn focus_session(p: &Proc) {
    SESSIONS.with(|s| {
        if let Some(pane) = s.borrow().get(&p.id) {
            pane.window.set_visible(true);
            HIDDEN_OWNERS.with(|h| { h.borrow_mut().remove(&p.id); });
            pane.window.set_minimized(false);
            pane.window.set_focus();
        }
    });
}

/// A window ending is never a surprise here (closing it is how people leave).
pub fn reap(p: Proc) -> bool {
    drop(p);
    false
}

/// A new window's size: what was asked for, or what this screen has room for. macOS shrinks a window
/// that is too big when it first shows it, but may give it the old size back later, partly off screen.
fn size_on_screen(width: f64, height: f64) -> LogicalSize<f64> {
    const TITLE_BAR: f64 = 32.0;
    let room = objc2::MainThreadMarker::new().and_then(objc2_app_kit::NSScreen::mainScreen).map(|s| s.visibleFrame().size);
    match room {
        Some(r) if r.width > 0.0 && r.height > TITLE_BAR => LogicalSize::new(width.min(r.width), height.min(r.height - TITLE_BAR)),
        _ => LogicalSize::new(width, height),
    }
}

fn open_window(target: &EventLoopWindowTarget<Wake>, id: String, url: String, title: String, opts: HostOpts) {
    let window = match WindowBuilder::new()
        .with_title(&title)
        .with_fullscreen(opts.fullscreen.then_some(Fullscreen::Borderless(None)))
        .with_inner_size(size_on_screen(1280.0, 800.0))
        .with_min_inner_size(LogicalSize::new(480.0, 320.0))
        .build(target)
    {
        Ok(w) => w,
        Err(e) => return super::post(Event::Session(id, json!({"ev": "error", "kind": "other", "msg": tr!("app.window.openFailed", error = e)}))),
    };
    let sid = id.clone();
    let window_id = window.id();
    let popup_id = id.clone();
    let popup_target = (*target).clone();
    let popup_origin = url.parse::<http::Uri>().ok().and_then(|u| u.authority().map(|a| a.to_string())).unwrap_or_default();
    let view = WebViewBuilder::new()
        .with_initialization_script(&crate::i18n::init_script())
        .with_url(&url)
        .with_accept_first_mouse(true)
        .with_devtools(std::env::var_os("ITDA_DEVTOOLS").is_some())
        .with_back_forward_navigation_gestures(false)
        .with_background_color((24, 24, 24, 255))
        .with_ipc_handler(move |req| {
            let Ok(v) = serde_json::from_str::<Value>(req.body()) else { return };
            if v["ev"] == "apple-screen-sharing" { apple_screen_sharing(&sid); return; }
            if v["ev"] == "trace" { crate::log!("viewer trace: {}", v["text"].as_str().unwrap_or("")); return; }
            if v["ev"] == "monitor-close" || v["ev"] == "monitor-remove" {
                let screen = if v["ev"] == "monitor-remove" { v["screen"].as_u64().and_then(|n| u32::try_from(n).ok()) } else { None };
                let _ = MONITOR_CLOSE.try_with(|q| q.borrow_mut().push((sid.clone(), screen)));
                return wake();
            }
            if v["ev"] == "monitor-window" {
                if let Some(screen)=v["screen"].as_u64().and_then(|n|u32::try_from(n).ok()) {
                    if v["action"] == "full" {MONITOR_FULL.with(|q|q.borrow_mut().push((sid.clone(),screen)));}
                    if v["action"] == "close" {MONITOR_CLOSE.with(|q|q.borrow_mut().push((sid.clone(),Some(screen))));}
                    wake();
                }
                return;
            }
            if v["ev"] == "monitor-state" {
                let full=v["mode"]==2 && v["full"]==true && v["screens"].as_array().is_some_and(|s|s.len()>1);
                SESSIONS.with(|all| {if let Some(p)=all.borrow().get(&sid) {
                    if full && p.window.fullscreen().is_none() {
                        MONITOR_AUTO_FULL.with(|f| {f.borrow_mut().insert(sid.clone());});
                        p.window.set_fullscreen(Some(Fullscreen::Borderless(p.window.current_monitor())));
                    } else if !full && MONITOR_AUTO_FULL.with(|f| f.borrow_mut().remove(&sid)) {p.window.set_fullscreen(None);}
                }});
                return;
            }
            // The viewer's "Itda folder" (a Remote Desktop with this Mac's Itda folder as its
            // drive): that folder, in Finder. Only ever ~/Itda.
            if v["ev"] == "open-drive-folder" {
                match crate::rdp_drive::folder() {
                    Ok(dir) => {
                        if let Err(e) = Command::new("/usr/bin/open").arg(&dir).spawn().map(crate::tunnel::reap_detached) {
                            crate::log!("open the Itda folder: {e}");
                        }
                    }
                    Err(e) => crate::log!("the Itda folder: {e}"),
                }
                return;
            }
            // The page gets no answer from this app. Its connection still open here: only busy.
            if v["ev"] == "link-stuck" {
                if v["attempt"].as_str().is_some_and(|a| !a.is_empty() && !crate::gateway::attempt_open(a)) && is_current_window(&sid, window_id) {
                    SESSIONS.with(|all| {
                        if let Some(p) = all.borrow().get(&sid) {
                            replace_web_network(&sid, &p.view);
                        }
                    });
                }
                return;
            }
            if v["ev"] == "fullscreen" {
                TO_FULL.with(|f| f.borrow_mut().push(sid.clone()));
                return wake();
            }
            if v["ev"] == "clip" {
                if is_current_window(&sid, window_id) && can_receive_rfb_clipboard(&sid) {
                    if let Some(text) = v["text"].as_str() {
                        apply_remote_clipboard(&sid, text);
                    }
                }
                return;
            }
            // Text copied before connecting: its window came forward before there was a page
            // to take it.
            if v["ev"] == "connected" && is_current_window(&sid, window_id) {
                tell_full(&sid);
                CLIP_SEEN.with(|c| c.borrow_mut().connected(&sid));
                if is_front_session(&sid) {
                    offer_clipboard(&sid);
                }
            }
            if v["ev"] == "opts" {
                if !is_current_window(&sid, window_id) {
                    return;
                }
                if let Ok(opts) = serde_json::from_value(v["opts"].clone()) {
                    // The live policy takes effect here even if saving the options later fails.
                    set_session_clipboard(&sid, opts);
                }
            }
            super::post(Event::Session(sid.clone(), v));
        })
        .with_navigation_handler(|u| u.starts_with("http://127.0.0.1:") || u.starts_with("about:"))
        .with_new_window_req_handler(move |u, features| {
            if let Ok(uri) = u.parse::<http::Uri>() {
                if uri.scheme_str() == Some("http") && uri.authority().is_some_and(|a| a.as_str() == popup_origin)
                    && matches!(uri.path(), "/" | "/index.html") {
                    let query = uri.query().unwrap_or("");
                    let arg = |key: &str| query.split('&').find_map(|part| part.split_once('=').filter(|(k,_)| *k == key).map(|(_,v)| v));
                    if arg("open") == Some(popup_id.as_str()) {
                        if let Some(screen) = arg("mirror").and_then(|v| v.parse::<u32>().ok()) {
                            let index = arg("mirror_index").and_then(|v| v.parse::<usize>().ok()).unwrap_or(1).min(15);
                            return open_monitor_window(&popup_target, &popup_id, screen, index, arg("monitor_full")==Some("1"), arg("monitor_w").and_then(|v|v.parse::<u32>().ok()).unwrap_or(1100), arg("monitor_h").and_then(|v|v.parse::<u32>().ok()).unwrap_or(740), features);
                        }
                    }
                }
            }
            if u.starts_with("https://") { open(&u); }
            wry::NewWindowResponse::Deny
        })
        .build(&window);
    match view {
        Ok(view) => SESSIONS.with(|s| {
            // Only the strict same-origin mirror handler above can create popups.
            unsafe { view.webview().configuration().preferences().setJavaScriptCanOpenWindowsAutomatically(true); }
            s.borrow_mut().insert(id.clone(), Pane { window, view });
            set_session_clipboard(&id, opts);
        }),
        Err(e) => super::post(Event::Session(id, json!({"ev": "error", "kind": "other", "msg": tr!("app.window.viewFailed", error = e)}))),
    }
}

fn open_monitor_window(target: &EventLoopWindowTarget<Wake>, owner: &str, screen: u32, index: usize, full: bool, remote_w: u32, remote_h: u32, features: wry::NewWindowFeatures) -> wry::NewWindowResponse {
    let key = (owner.to_string(), screen);
    if MONITOR_PANES.with(|p| p.borrow().contains_key(&key)) { return wry::NewWindowResponse::Deny; }
    if MONITOR_PANES.with(|p| p.borrow().keys().filter(|(id,_)| id == owner).count()) >= 15 { return wry::NewWindowResponse::Deny; }
    let local = SESSIONS.with(|all| {
        let all = all.borrow(); let p = all.get(owner)?;
        let current = p.window.current_monitor();
        let others: Vec<_> = p.window.available_monitors().filter(|m| Some(m) != current.as_ref()).collect();
        Some((others.get(index.saturating_sub(1)).cloned(), current))
    });
    let Some((other, current)) = local else { return wry::NewWindowResponse::Deny };
    let monitor = other.clone().or(current);
    let label = home(|m| m.hosts.iter().find(|h| h.id == owner).map(|h| h.label().to_string()).unwrap_or_else(|| crate::APP.into()));
    let mut builder = WindowBuilder::new().with_title(tr!("app.monitor.title", name = label, n = index+1))
        .with_inner_size(LogicalSize::new(1100.0,740.0)).with_min_inner_size(LogicalSize::new(480.0,320.0));
    if let Some(mon) = monitor.clone() {
        let size = mon.size(); let pos = mon.position(); let scale = mon.scale_factor();
        let rw=remote_w.clamp(320,16384) as f64;let rh=remote_h.clamp(200,16384) as f64;
        let fit=(size.width as f64/scale*0.88/rw).min(size.height as f64/scale*0.82/rh).min(1.0);
        builder = builder.with_inner_size(LogicalSize::new((rw*fit).max(480.0),(rh*fit).max(320.0)))
            .with_position(tao::dpi::PhysicalPosition::new(pos.x+40+(if other.is_none(){index as i32*32}else{0}),pos.y+45+(if other.is_none(){index as i32*24}else{0})));
        if full && other.is_some() { builder = builder.with_fullscreen(Some(Fullscreen::Borderless(Some(mon)))); }
    }
    let Ok(window) = builder.build(target) else { return wry::NewWindowResponse::Deny };
    // The related configuration shares the owner's IPC controller. Never register a
    // second handler with the same WebKit name (nor remove it when a mirror is dropped).
    let view = WebViewBuilder::new().with_webview_configuration(features.opener.target_configuration)
        .with_background_color((24,24,24,255)).with_accept_first_mouse(true).with_back_forward_navigation_gestures(false)
        .with_navigation_handler(|u| u.starts_with("http://127.0.0.1:") || u == "about:blank")
        .with_new_window_req_handler(|_,_| wry::NewWindowResponse::Deny).build(&window);
    let Ok(view) = view else { return wry::NewWindowResponse::Deny };
    let webview=view.webview().into_super();
    MONITOR_PANES.with(|p| {p.borrow_mut().insert(key,Pane {window,view});});
    wry::NewWindowResponse::Create { webview }
}
fn close_monitor(owner: &str, screen: u32) {
    let removed=MONITOR_PANES.with(|p| p.borrow_mut().remove(&(owner.to_string(),screen)));
    if removed.is_none() { return; }
    SESSIONS.with(|s| {if let Some(p)=s.borrow().get(owner) {
        let _=p.view.evaluate_script(&format!("window.ItdaMonitorOwner?.closed({screen})"));
    }});
    drop(removed);
    if HIDDEN_OWNERS.with(|h| h.borrow().contains(owner)) && !MONITOR_PANES.with(|p| p.borrow().keys().any(|(id,_)| id==owner)) {
        TO_CLOSE.with(|q| q.borrow_mut().push(owner.to_string()));
    }
}

/// End WebKit's network process, which every window here shares; WebKit starts another at the next
/// request. On a Mac that ran out of memory it can hang for good: a connection that is over stays
/// open to its page, and nothing the page asks gets out. WebKit has no public call for this, and its
/// own one only asks the process to exit, which a hung one may never do: so it is killed.
fn replace_web_network(id: &str, view: &wry::WebView) {
    use objc2::runtime::AnyObject;
    use objc2::{msg_send, sel};
    extern "C" {
        fn kill(pid: i32, signal: i32) -> i32;
    }
    const SIGKILL: i32 = 9;
    let webview = view.webview();
    let done = unsafe {
        let config: *mut AnyObject = msg_send![&*webview, configuration];
        let store: *mut AnyObject = msg_send![config, websiteDataStore];
        let knows: bool = msg_send![store, respondsToSelector: sel!(_networkProcessIdentifier)];
        let pid: i32 = if knows { msg_send![store, _networkProcessIdentifier] } else { 0 };
        let can: bool = msg_send![store, respondsToSelector: sel!(_terminateNetworkProcess)];
        if pid > 1 && kill(pid, SIGKILL) == 0 {
            "killed it"
        } else if can {
            let _: () = msg_send![store, _terminateNetworkProcess];
            "asked it to exit"
        } else {
            "this WebKit can't replace it"
        }
    };
    crate::log!("window {id}: its connection is over and WebKit's network process doesn't answer; {done}");
}

/// Run `js` in connection `id`'s window (its web viewer).
pub(super) fn session_eval(id: &str, js: &str) {
    SESSIONS.with(|s| {
        if let Some(p) = s.borrow().get(id) {
            let _ = p.view.evaluate_script(js);
        }
    });
}

/// Run `f` on the pane whose window is `id`, whichever kind it is.
fn with_pane(id: WindowId, f: impl FnOnce(&Pane)) {
    fn find<K>(all: &HashMap<K, Pane>, id: WindowId) -> Option<&Pane> {
        all.values().find(|p| p.window.id() == id)
    }
    let mut f = Some(f);
    HOME_PANE.with(|p| if let Some(p) = p.borrow().as_ref().filter(|p| p.window.id() == id) { if let Some(f) = f.take() { f(p) } });
    for panes in [&SESSIONS, &FILE_PANES] {
        panes.with(|p| if let Some(p) = find(&p.borrow(), id) { if let Some(f) = f.take() { f(p) } });
    }
    MONITOR_PANES.with(|p| if let Some(p) = find(&p.borrow(), id) { if let Some(f) = f.take() { f(p) } });
}

/// A window that leaves full screen gets its title bar back from Tao, which then hands the
/// keyboard to its own view, in the main queue: what is typed next would be lost. Give it back to
/// the page after that.
fn page_keeps_keyboard(id: WindowId) {
    let mut left = false;
    with_pane(id, |p| {
        let full = p.window.fullscreen().is_some();
        left = WAS_FULL.with(|w| if full { w.borrow_mut().insert(id); false } else { w.borrow_mut().remove(&id) });
    });
    if left {
        dispatch2::DispatchQueue::main().exec_async(move || with_pane(id, |p| {
            let _ = p.view.focus();
        }));
    }
}

/// Tell connection `id`'s page whether its window is full screen (however it got there: its
/// button, the green one, or the option to start so); the page ignores what it already knows.
fn tell_full(id: &str) {
    SESSIONS.with(|s| {
        if let Some(p) = s.borrow().get(id) {
            let _ = p.view.evaluate_script(&format!("window.itdaFull&&itdaFull({})", p.window.fullscreen().is_some()));
        }
    });
}

/// The text each connected session was last given or brought here, so that it isn't sent twice.
/// One that hasn't connected yet has no entry: it can't take any.
#[derive(Default)]
struct ClipSeen(HashMap<String, String>);

impl ClipSeen {
    fn connected(&mut self, id: &str) {
        self.0.entry(id.to_owned()).or_default();
    }
    fn has(&mut self, id: &str, text: &str) {
        if let Some(seen) = self.0.get_mut(id) {
            *seen = text.to_owned();
        }
    }
    /// Whether to give `text` to this session now (it counts as given).
    fn offer(&mut self, id: &str, text: &str) -> bool {
        let new = self.0.get(id).is_some_and(|seen| seen != text);
        if new {
            self.has(id, text);
        }
        new
    }
    fn closed(&mut self, id: &str) {
        self.0.remove(id);
    }
}

struct SessionClipboard {
    // Identifies this enable period, including across a close and reopen of the same host.
    token: Arc<()>,
    bridge: Option<crate::clip_ssh::Bridge>,
}

fn update_session_clipboard(
    sessions: &mut HashMap<String, SessionClipboard>,
    id: &str,
    opts: HostOpts,
    start_bridge: impl FnOnce(Arc<()>) -> Option<crate::clip_ssh::Bridge>,
) {
    if opts.view_only || !opts.clipboard {
        sessions.remove(id);
    } else if !sessions.contains_key(id) {
        let token = Arc::new(());
        let bridge = start_bridge(token.clone());
        sessions.insert(id.to_owned(), SessionClipboard { token, bridge });
    }
}

fn set_session_clipboard(id: &str, opts: HostOpts) {
    CLIP_SESSIONS.with(|sessions| {
        update_session_clipboard(&mut sessions.borrow_mut(), id, opts, |token| {
            let session = id.to_owned();
            crate::clip_ssh::start(id, move |text| {
                if !is_front_session(&session) {
                    return;
                }
                if let Some(proxy) = PROXY.get() {
                    let _ = proxy.lock().unwrap().send_event(Wake::SshClipboard {
                        id: session.clone(), token: token.clone(), text,
                    });
                }
            })
        });
    });
}

fn is_current_window(id: &str, window_id: WindowId) -> bool {
    SESSIONS.with(|s| s.borrow().get(id).is_some_and(|pane| pane.window.id() == window_id))
}

fn can_receive_rfb_clipboard(id: &str) -> bool {
    is_front_session(id) && CLIP_SESSIONS.with(|s| s.borrow().contains_key(id))
}

/// The UI thread handles both transports in delivery order.
fn apply_remote_clipboard(id: &str, text: &str) {
    crate::host_mac::clipboard_set(text);
    CLIP_SEEN.with(|c| c.borrow_mut().has(id, text));
}

fn is_front_session(id: &str) -> bool {
    FRONT_SESSION.lock().unwrap().as_deref() == Some(id)
}

fn accept_ssh_clipboard(id: &str, token: &Arc<()>) -> bool {
    is_front_session(id)
        && CLIP_SESSIONS.with(|s| s.borrow().get(id).is_some_and(|c| Arc::ptr_eq(&c.token, token)))
}

#[cfg(test)]
mod session_clipboard_tests {
    use super::*;

    #[test]
    fn text_copied_before_connecting_waits_for_the_connection() {
        let mut seen = ClipSeen::default();
        assert!(!seen.offer("a", "one"), "the window is up but nothing can take the text yet");
        seen.connected("a");
        assert!(seen.offer("a", "one"), "given once connected");
        assert!(!seen.offer("a", "one"), "but not twice");
        seen.connected("b");
        assert!(seen.offer("b", "one"), "another device hasn't had it");
        seen.has("a", "from a");
        assert!(!seen.offer("a", "from a"), "not sent back where it came from");
        assert!(seen.offer("b", "from a"));
        seen.connected("a");
        assert!(!seen.offer("a", "from a"), "a new link in the same window keeps what it had");
        seen.closed("a");
        assert!(!seen.offer("a", "from a"));
        seen.connected("a");
        assert!(seen.offer("a", "from a"), "a new window starts afresh");
    }

    #[test]
    fn clipboard_delivery_requires_the_focused_enabled_session() {
        let id = "clipboard-test-session";
        let enabled = HostOpts::default();
        let disabled = [
            HostOpts { view_only: true, ..enabled },
            HostOpts { clipboard: false, ..enabled },
        ];
        *FRONT_SESSION.lock().unwrap() = Some(id.to_owned());
        let starts = std::cell::Cell::new(0);
        let update = |opts| {
            CLIP_SESSIONS.with(|sessions| {
                let mut sessions = sessions.borrow_mut();
                update_session_clipboard(&mut sessions, id, opts, |_| {
                    starts.set(starts.get() + 1);
                    None
                });
                sessions.get(id).map(|session| session.token.clone())
            })
        };
        for opts in disabled {
            assert!(update(opts).is_none(), "a restricted session has no SSH bridge");
            assert!(!can_receive_rfb_clipboard(id));
            let old = update(enabled).unwrap();
            assert!(can_receive_rfb_clipboard(id));
            assert!(accept_ssh_clipboard(id, &old));
            assert!(Arc::ptr_eq(&old, &update(HostOpts { stats: true, ..enabled }).unwrap()));
            assert!(update(opts).is_none(), "turning sharing off removes its bridge");
            assert!(!can_receive_rfb_clipboard(id));
            assert!(!accept_ssh_clipboard(id, &old));
            let current = update(enabled).unwrap();
            assert!(!accept_ssh_clipboard(id, &old), "a queued copy cannot survive re-enabling");
            assert!(accept_ssh_clipboard(id, &current));
            *FRONT_SESSION.lock().unwrap() = Some("other-device".into());
            assert!(!can_receive_rfb_clipboard(id));
            assert!(!accept_ssh_clipboard(id, &current));
            *FRONT_SESSION.lock().unwrap() = Some(id.to_owned());
            CLIP_SESSIONS.with(|sessions| sessions.borrow_mut().remove(id));
            assert!(!can_receive_rfb_clipboard(id));
            assert!(!accept_ssh_clipboard(id, &current));
        }
        *FRONT_SESSION.lock().unwrap() = None;
        assert_eq!(starts.get(), 4, "only initial enables and re-enables start a bridge");
    }
}

/// Text copied on this Mac goes to the connection when it connects or its window comes forward.
fn offer_clipboard(id: &str) {
    // (Read natively: pbpaste decodes by the locale, and one opened from the Finder has none.)
    let text = crate::host_mac::clipboard_get().ok().flatten().unwrap_or_default();
    if text.is_empty() || text.len() > 256 << 10 || !CLIP_SEEN.with(|c| c.borrow_mut().offer(id, &text)) {
        return;
    }
    SESSIONS.with(|s| {
        if let Some(p) = s.borrow().get(id) {
            let _ = p.view.evaluate_script(&format!("window.itdaPaste&&itdaPaste({})", json!(text)));
        }
    });
    // A Mac whose screen comes from Screen Sharing gets it over SSH as well.
    CLIP_SESSIONS.with(|sessions| {
        if let Some(bridge) = sessions.borrow().get(id).and_then(|c| c.bridge.as_ref()) {
            bridge.send(&text);
        }
    });
}

/// Open and close the windows asked for while handling the last event.
fn flush(target: &EventLoopWindowTarget<Wake>) {
    let file_requests = FILE_REQUESTS.with(|q| std::mem::take(&mut *q.borrow_mut()));
    let files_changed = !file_requests.is_empty();
    for (id, close, new, path) in file_requests {
        if close { crate::files::preview::revoke_owner(&id); if let Some(page) = FILE_PAGES.with(|p| p.borrow_mut().remove(&id)) {crate::files::release_page(&page);}
            let pane = FILE_PANES.with(|p| p.borrow_mut().remove(&id)); FILE_HOSTS.with(|p| {p.borrow_mut().remove(&id);}); drop(pane); continue; }
        let existing = if new { None } else { FILE_HOSTS.with(|p| p.borrow().iter().find(|(_,host)| *host == &id).map(|(key,_)| key.clone())) };
        let exists = FILE_PANES.with(|p| {
            let panes = p.borrow();
            if let Some(p) = existing.as_ref().and_then(|key| panes.get(key)) { p.window.set_minimized(false); p.window.set_focus(); true } else { false }
        });
        if exists { continue; }
        let window_id = crate::store::new_id();
        let title = files_title(&id);
        let zoom = super::zoom_factor(home(|m| m.settings.zoom));
        match WindowBuilder::new().with_title(title).with_titlebar_transparent(true).with_title_hidden(true).with_fullsize_content_view(true).with_inner_size(LogicalSize::new(1000.0, 700.0)).with_min_inner_size(files_min_size(zoom)).build(target) {
            Ok(window) => match home_view(&window, home(|m| is_dark(&m.settings)), Some(&id), Some(&window_id), path.as_deref()) {
                Ok(view) => { crate::log!("file window up: {id}"); let _ = view.zoom(zoom); FILE_HOSTS.with(|p| {p.borrow_mut().insert(window_id.clone(), id);}); FILE_PANES.with(|p| { p.borrow_mut().insert(window_id, Pane { window, view }); }); }
                Err(e) => { crate::files::preview::revoke_owner(&window_id); crate::log!("files webview: {e}"); },
            },
            Err(e) => crate::log!("files window: {e}"),
        }
    }
    if files_changed { super::send_hosts(); }
    for (owner, screen) in MONITOR_CLOSE.with(|q| std::mem::take(&mut *q.borrow_mut())) {
        if let Some(screen)=screen { close_monitor(&owner,screen); }
        else {
            HIDDEN_OWNERS.with(|h| {h.borrow_mut().remove(&owner);});
            SESSIONS.with(|s| {if let Some(p)=s.borrow().get(&owner) {p.window.set_visible(true);p.window.set_focus();}});
            MONITOR_PANES.with(|p| p.borrow_mut().retain(|(id,_),_| id!=&owner));
        }
    }
    for (owner,screen) in MONITOR_FULL.with(|q| std::mem::take(&mut *q.borrow_mut())) {
        MONITOR_PANES.with(|p| {if let Some(p)=p.borrow().get(&(owner,screen)) {p.window.set_fullscreen(if p.window.fullscreen().is_some(){None}else{Some(Fullscreen::Borderless(p.window.current_monitor()))});}});
    }
    for id in TO_CLOSE.with(|c| std::mem::take(&mut *c.borrow_mut())) {
        crate::gateway::close_local(&id);
        HIDDEN_OWNERS.with(|h| {h.borrow_mut().remove(&id);});
        MONITOR_AUTO_FULL.with(|h| {h.borrow_mut().remove(&id);});
        MONITOR_PANES.with(|p| p.borrow_mut().retain(|(owner,_),_| owner!=&id));
        CLIP_SESSIONS.with(|s| s.borrow_mut().remove(&id));
        CLIP_SEEN.with(|c| c.borrow_mut().closed(&id));
        {
            let mut front = FRONT_SESSION.lock().unwrap();
            if front.as_deref() == Some(id.as_str()) {
                *front = None;
            }
        }
        if let Some(p) = SESSIONS.with(|s| s.borrow_mut().remove(&id)) {
            drop(p);
            super::post(Event::Exit(id));
        }
    }
    for id in TO_FULL.with(|f| std::mem::take(&mut *f.borrow_mut())) {
        SESSIONS.with(|s| {
            if let Some(p) = s.borrow().get(&id) {
                p.window.set_fullscreen(if p.window.fullscreen().is_some() { None } else { Some(Fullscreen::Borderless(None)) });
            }
        });
    }
    for (id, url, title, opts) in TO_OPEN.with(|o| std::mem::take(&mut *o.borrow_mut())) {
        open_window(target, id, url, title, opts);
    }
}

// ---------------------------------------------------------------- the app

const MENU_SETTINGS: &str = "settings";
const MENU_QUIT: &str = "quit";
const MENU_NEW: &str = "new";
const MENU_FILE_NEW: &str = "file-window-new";
const MENU_HELP: &str = "help";
const MENU_HOME: &str = "home";
const MENU_LANG: &str = "lang-";

thread_local! {
    /// The menu bar in use (kept alive here; replaced when the language changes).
    static MENU: RefCell<Option<Menu>> = const { RefCell::new(None) };
}
fn set_menu() {
    let m = menu();
    m.init_for_nsapp();
    MENU.with(|old| *old.borrow_mut() = Some(m));
}

/// The menu bar. Without Edit items, ⌘C/⌘V/⌘A don't work in WKWebView text fields.
fn menu() -> Menu {
    let about = AboutMetadata {
        name: Some(crate::APP.into()),
        version: Some(env!("CARGO_PKG_VERSION").into()),
        comments: Some(tr!("app.about.comments").into()),
        website: Some("https://jiun.dev/itda/".into()),
        ..Default::default()
    };
    let item = |id: &str, text: &str, key: Option<(Modifiers, Code)>| MenuItem::with_id(id, text, true, key.map(|(m, c)| Accelerator::new(Some(m), c)));
    let settings = item(MENU_SETTINGS, tr!("app.menu.settings"), Some((Modifiers::SUPER, Code::Comma)));
    // Not the predefined Quit: it would end the app at once, mid-transfer.
    let quit = item(MENU_QUIT, &tr!("app.menu.quit", app = crate::APP), Some((Modifiers::SUPER, Code::KeyQ)));
    // Settings → Language, also here: the current choice is checked.
    let langs: Vec<CheckMenuItem> = super::language_items().into_iter().map(|(v, text, on)| CheckMenuItem::with_id(format!("{MENU_LANG}{v}"), text, true, on, None)).collect();
    let language = Submenu::new(tr!("app.menu.language"), true);
    for item in &langs {
        let _ = language.append(item);
    }
    let app = Submenu::with_items(
        crate::APP,
        true,
        &[
            &PredefinedMenuItem::about(None, Some(about)),
            &PredefinedMenuItem::separator(),
            &settings,
            &language,
            &PredefinedMenuItem::separator(),
            &PredefinedMenuItem::services(None),
            &PredefinedMenuItem::separator(),
            &PredefinedMenuItem::hide(None),
            &PredefinedMenuItem::hide_others(None),
            &PredefinedMenuItem::show_all(None),
            &PredefinedMenuItem::separator(),
            &quit,
        ],
    );
    let new = item(MENU_NEW, tr!("app.menu.newConnection"), Some((Modifiers::SUPER, Code::KeyN)));
    let new_file = item(MENU_FILE_NEW, tr!("app.menu.newFileWindow"), None);
    let file = Submenu::with_items(tr!("app.menu.file"), true, &[&new_file, &new, &PredefinedMenuItem::separator(), &PredefinedMenuItem::close_window(None)]);
    let edit = Submenu::with_items(
        tr!("app.menu.edit"),
        true,
        &[
            &PredefinedMenuItem::undo(None),
            &PredefinedMenuItem::redo(None),
            &PredefinedMenuItem::separator(),
            &item("file-cut", tr!("app.menu.cut"), Some((Modifiers::SUPER, Code::KeyX))),
            &item("file-copy", tr!("app.menu.copy"), Some((Modifiers::SUPER, Code::KeyC))),
            &item("file-paste", tr!("app.menu.paste"), Some((Modifiers::SUPER, Code::KeyV))),
            &PredefinedMenuItem::select_all(None),
        ],
    );
    let view = Submenu::with_items(tr!("app.menu.view"), true, &[&PredefinedMenuItem::fullscreen(None)]);
    let home_item = item(MENU_HOME, tr!("app.menu.home"), Some((Modifiers::SUPER, Code::Digit1)));
    let window = Submenu::with_items(
        tr!("app.menu.window"),
        true,
        &[&PredefinedMenuItem::minimize(None), &PredefinedMenuItem::maximize(None), &PredefinedMenuItem::separator(), &home_item],
    );
    let help_item = item(MENU_HELP, tr!("app.menu.helpItem"), None);
    let help = Submenu::with_items(tr!("app.menu.help"), true, &[&help_item]);
    let m = Menu::new();
    for s in [app, file, edit, view, window, help].iter().flatten() {
        let _ = m.append(s);
    }
    m
}

fn on_menu(id: &muda::MenuId) {
    if id.as_ref() == MENU_QUIT { super::request_quit(super::QuitReason::User); return; }
    if let Some(pref) = id.as_ref().strip_prefix(MENU_LANG) {
        super::set_language(pref);
        // Rebuilt even when nothing changed: clicking the checked item unchecks it.
        set_menu();
        return;
    }
    if let Some(action)=match id.as_ref(){"file-copy"=>Some("copy"),"file-cut"=>Some("cut"),"file-paste"=>Some("paste"),_=>None}{
        let script=format!("window.ItdaFiles?.nativeEdit({})",json!(action));
        let handled=FILE_PANES.with(|p|{let p=p.borrow();if let Some(p)=p.values().find(|p|p.window.is_focused()){let _=p.view.evaluate_script(&script);true}else{false}})
            || HOME_PANE.with(|p|p.borrow().as_ref().is_some_and(|p|{if p.window.is_focused(){let _=p.view.evaluate_script(&script);true}else{false}}));
        if !handled{native_files::system_edit(action);}
        return;
    }
    if id.as_ref() == MENU_FILE_NEW || id.as_ref() == MENU_NEW {
        let script = format!("window.ItdaFiles?.nativeNew({})", id.as_ref() == MENU_FILE_NEW);
        let handled = FILE_PANES.with(|p| { let p=p.borrow(); if let Some(p)=p.values().find(|p|p.window.is_focused()) {let _=p.view.evaluate_script(&script);true}else{false} })
            || HOME_PANE.with(|p| p.borrow().as_ref().is_some_and(|p| {if p.window.is_focused(){let _=p.view.evaluate_script(&script);true}else{false}}));
        if handled { return; }
        if id.as_ref() == MENU_FILE_NEW { files_new_window(crate::files::locations::NETWORK); return; }
    }
    show_home();
    match id.as_ref() {
        MENU_SETTINGS => send(json!({"type": "go", "page": "settings"})),
        MENU_HELP => send(json!({"type": "go", "page": "help"})),
        MENU_NEW => send(json!({"type": "new"})),
        _ => {}
    }
}

fn home_view(window: &Window, dark: bool, file: Option<&str>, file_window: Option<&str>, file_path: Option<&str>) -> wry::Result<WebView> {
    let bg = if dark { (32, 32, 32, 255) } else { (243, 243, 243, 255) };
    let drop_id = file_window.map(str::to_string);
    let drag_id = file_window.map(str::to_string);
    let protocol_owner = file_window.unwrap_or("home").to_string();
    let ipc_owner = protocol_owner.clone();
    let navigation_owner = protocol_owner.clone();
    let view = WebViewBuilder::new()
        .with_initialization_script(&format!("{}window.itdaNativeFiles=true;window.ITDA_FILE_PATH={};", crate::i18n::init_script(), json!(file_path)))
        .with_accept_first_mouse(file.is_some())
        .with_custom_protocol("itda".into(), move |_id, req| {
            if req.uri().path().starts_with("/preview/") { return crate::files::preview::response(&protocol_owner, &req); }
            let resp = match super::asset(req.uri().path()) {
                Some((body, mime)) => http::Response::builder().header("Content-Type", mime).header("Cache-Control", "no-store").body(body),
                None => http::Response::builder().status(404).body(Cow::Borrowed(&b"not found"[..])),
            };
            resp.unwrap_or_else(|_| http::Response::new(Cow::Borrowed(&b""[..])))
        })
        .with_drag_drop_handler(move |event| {
            if let wry::DragDropEvent::Drop { paths, position } = event {
                super::post(Event::Page(json!({"type":"files_drop","window":drop_id,"paths":paths,"position":[position.0,position.1],"origin":native_files::drop_origin()})));
            }
            true
        })
        .with_ipc_handler(move |req| match serde_json::from_str::<Value>(req.body()) {
            // Handled after this callback returns, like every other event.
            Ok(v) => {
                if !crate::files::preview::admit_ipc(&v, &ipc_owner) { return; }
                match v["cmd"].as_str() {
                    Some("apple_screen_sharing") => { apple_screen_sharing(v["id"].as_str().unwrap_or("")); return; }
                    Some("files_system_edit") => {native_files::system_edit(v["action"].as_str().unwrap_or(""));return;}
                    Some("files_native_copy") => { native_files::copy(v); return; }
                    Some("files_native_paste") => { native_files::paste(v); return; }
                    Some("files_native_drag") => {
                        let id=crate::files::scoped_id(v["id"].as_str().unwrap_or(""), &v["window"]);
                        // Release the pane-map borrow before calling AppKit, which can
                        // enter a nested drag event loop and run window callbacks.
                        let view=if let Some(window_id)=&drag_id {
                            FILE_PANES.with(|panes|panes.borrow().get(window_id).map(|p|p.view.webview()))
                        } else { HOME_PANE.with(|pane|pane.borrow().as_ref().map(|p|p.view.webview())) };
                        let result=view.ok_or_else(||tr!("fx.windowNotFound").to_string()).and_then(|view|native_files::drag(&view,v));
                        if let Err(error)=result { super::post(Event::Page(json!({"type":"files_native_drag_end","id":id,"error":error}))); }
                        return;
                    }
                    _ => {}
                }
                if v["cmd"] == "files_drag" {
                    if let Some(id) = &drag_id {
                        FILE_PANES.with(|panes| { if let Some(p) = panes.borrow().get(id) { let _ = p.window.drag_window(); } });
                    }
                    return;
                }
                QUEUE.lock().unwrap().push(Event::Session("__ipc".into(), v));
                wake();
            }
            Err(e) => crate::log!("ipc: bad message {e}"),
        })
        .with_navigation_handler(move |url| {
            // External links open in the browser, never inside the app.
            if url.starts_with("itda://") {
                crate::files::preview::revoke_owner(&navigation_owner);
                return true;
            }
            if url.starts_with("https://") {
                open(&url);
            }
            false
        })
        .with_new_window_req_handler(|_, _| wry::NewWindowResponse::Deny)
        .with_url(format!("itda://localhost/index.html{}", file.map(|id| {
            let host = id.bytes().map(|b| format!("%{b:02X}")).collect::<String>();
            format!("?files={host}&fileWindow={}", file_window.unwrap_or(""))
        }).unwrap_or_default()))
        .with_background_color(bg)
        .with_devtools(std::env::var_os("ITDA_DEVTOOLS").is_some())
        .with_back_forward_navigation_gestures(false)
        .build(window)?;
    native_files::register_drop(&view.webview());
    Ok(view)
}

pub fn run(quick: Option<String>) {
    super::init(quick);
    // Test hook: no windows; the page runs in a browser over the test bridge.
    if let Some(port) = std::env::var("ITDA_TEST_HTTP").ok().and_then(|p| p.parse::<u16>().ok()) {
        super::test_bridge::start(port);
        super::started();
        loop {
            let g = HEADLESS.0.lock().unwrap();
            let mut g = HEADLESS.1.wait_while(g, |w| !*w).unwrap();
            *g = false;
            drop(g);
            drain();
            // No windows here: say where each one would open, so a test can open it instead.
            for (id, url, ..) in TO_OPEN.with(|o| std::mem::take(&mut *o.borrow_mut())) {
                println!("session {id} {url}");
            }
            for id in TO_CLOSE.with(|o| std::mem::take(&mut *o.borrow_mut())) {
                println!("close {id}");
            }
        }
    }

    let event_loop = EventLoopBuilder::<Wake>::with_user_event().build();
    let _ = PROXY.set(Mutex::new(event_loop.create_proxy()));
    // Copying on this Mac while a connection window is in front sends it there at once (it
    // was sent only when the window came forward).
    std::thread::spawn(|| {
        let mut seen = crate::host_mac::clipboard_seq();
        loop {
            std::thread::sleep(std::time::Duration::from_millis(700));
            let now = crate::host_mac::clipboard_seq();
            if now != seen {
                seen = now;
                if let Some(p) = PROXY.get() {
                    if p.lock().unwrap().send_event(Wake::Pasteboard).is_err() {
                        return;
                    }
                }
            }
        }
    });
    MenuEvent::set_event_handler(Some(|e: MenuEvent| {
        if let Some(p) = PROXY.get() {
            let _ = p.lock().unwrap().send_event(Wake::Menu(e.id));
        }
    }));
    set_menu();
    let dark = home(|m| is_dark(&m.settings));
    // Started in the background (another Itda turning on high-performance sharing here over
    // SSH): no home window, only the permission helper; the Dock icon brings the home back.
    // Also when macOS reopens it mid-setup ("Quit & Reopen" after a permission is switched on).
    let background = crate::autostart::AT_LOGIN.load(std::sync::atomic::Ordering::Relaxed)
        || (crate::host_mac::enabled() && permission_guide::pending_recently());
    let window = WindowBuilder::new()
        .with_title(crate::APP)
        .with_inner_size(size_on_screen(1080.0, 720.0))
        .with_min_inner_size(LogicalSize::new(720.0, 500.0))
        .with_visible(!background)
        .build(&event_loop)
        .expect("window");
    let view = match home_view(&window, dark, None, None, None) {
        Ok(v) => v,
        Err(e) => {
            crate::log!("webview: {e}");
            return;
        }
    };
    HOME_PANE.with(|h| *h.borrow_mut() = Some(Pane { window, view }));
    apply_theme(dark);
    crate::log!("window up");
    super::started();
    // Missing permissions: guide them. Back from "Quit & Reopen" mid-setup: say it is done.
    if let Some(next) = permission_guide::next_missing() { permission_helper(Some(next)); }
    else if (crate::host_mac::enabled() && crate::host_mac::permissions() != (true,true)) || permission_guide::pending() { permission_helper(None); }
    #[cfg(debug_assertions)]
    if let Ok(url) = std::env::var("ITDA_NATIVE_VIEWER_TEST") {
        if url.parse::<http::Uri>().ok().is_some_and(|u| u.scheme_str()==Some("http") && u.host()==Some("127.0.0.1")) {
            open_window(&event_loop, "monitors-fixture".into(), url, "Itda monitor fixture".into(), HostOpts::default());
        }
    }

    event_loop.run(move |event, target, flow| {
        *flow = ControlFlow::Wait;
        match event {
            // Launched: AppKit has installed its own quit handler by now; ours replaces it.
            TaoEvent::NewEvents(tao::event::StartCause::Init) => {
                quit_event::install();
                crate::memwatch::never_suspend();
                let _ = crate::files::PROMISE_BUSY.set(native_files::promise_busy);
            }
            TaoEvent::LoopDestroyed => {
                permission_guide::shutdown();
                crate::files::shutdown();
                native_files::shutdown();
                CLIP_SESSIONS.with(|s| s.borrow_mut().clear());
                // Drop related views while all thread locals are still available.
                SESSIONS.with(|p| {for id in p.borrow().keys(){crate::gateway::close_local(id);}});
                let mirrors=MONITOR_PANES.with(|p| std::mem::take(&mut *p.borrow_mut()));drop(mirrors);
                let sessions=SESSIONS.with(|p| std::mem::take(&mut *p.borrow_mut()));drop(sessions);
                let files=FILE_PANES.with(|p| std::mem::take(&mut *p.borrow_mut()));drop(files);
                let pane=HOME_PANE.with(|p| p.borrow_mut().take());drop(pane);
                // Open connections' Procs live in HOME; end them now, not in its TLS destructor.
                let procs=home(|m| std::mem::take(&mut m.sessions));drop(procs);
                crate::log!("all native views released before thread-local teardown");
            },
            TaoEvent::UserEvent(Wake::Drain) => drain(),
            TaoEvent::UserEvent(Wake::Pasteboard) => {
                if let Some(id) = FRONT_SESSION.lock().unwrap().clone() {
                    offer_clipboard(&id);
                }
            }
            TaoEvent::UserEvent(Wake::SshClipboard { id, token, text }) => {
                // The watcher may have posted just before this session was disabled or closed.
                if accept_ssh_clipboard(&id, &token) {
                    apply_remote_clipboard(&id, &text);
                }
            }
            TaoEvent::UserEvent(Wake::Quit) => {
                native_files::release_test_pasteboard();
                *flow = ControlFlow::Exit;
            }
            TaoEvent::UserEvent(Wake::Permissions(v)) => permission_guide::handle(v,target),
            TaoEvent::UserEvent(Wake::Menu(id)) => on_menu(&id),
            // Clicking the Dock icon brings the home back; during permission setup (also when
            // `open` reaches the running app to show the helper) the helper instead, alone.
            TaoEvent::Reopen { .. } => if permission_guide::showing() { permission_helper(None) } else { show_home() },
            TaoEvent::Opened { urls } => {
                for url in urls {
                    match url.as_str().trim_end_matches('/') {
                        "itda://permissions" => {permission_helper(None);continue;},
                        "itda://permissions/screen" => {permission_helper(Some("screen"));continue;},
                        "itda://permissions/access" => {permission_helper(Some("access"));continue;},
                        _=>{}
                    }
                    if let Some(id) = crate::files::locations::device_from_url(url.as_str()) {
                        if id == crate::files::locations::NETWORK || home(|m| m.hosts.iter().any(|h| h.id == id)) { files_window(&id, false); }
                    }
                }
            }
            TaoEvent::WindowEvent { window_id, event, .. } => {
                if permission_guide::event(window_id,&event){return;}
                let is_home = HOME_PANE.with(|h| h.borrow().as_ref().is_some_and(|p| p.window.id() == window_id));
                let fid = FILE_PANES.with(|s| s.borrow().iter().find(|(_, p)| p.window.id() == window_id).map(|(k, _)| k.clone()));
                let mid = MONITOR_PANES.with(|s| s.borrow().iter().find(|(_,p)| p.window.id()==window_id).map(|(k,_)| k.clone()));
                let sid = SESSIONS.with(|s| s.borrow().iter().find(|(_, p)| p.window.id() == window_id).map(|(k, _)| k.clone()));
                match event {
                    // The home only hides: the web viewer and connections keep running.
                    WindowEvent::CloseRequested if is_home => with_home(|p| p.window.set_visible(false)),
                    WindowEvent::CloseRequested => {
                        if let Some(id) = fid { FILE_REQUESTS.with(|q| q.borrow_mut().push((id, true, false, None))); }
                        if let Some((owner,screen))=mid { close_monitor(&owner,screen); }
                        if let Some(id) = sid {
                            if MONITOR_PANES.with(|p| p.borrow().keys().any(|(owner,_)| owner==&id)) {
                                HIDDEN_OWNERS.with(|h| {h.borrow_mut().insert(id.clone());});
                                SESSIONS.with(|s| {if let Some(p)=s.borrow().get(&id) {p.window.set_visible(false);}});
                            } else {TO_CLOSE.with(|c| c.borrow_mut().push(id));}
                        }
                    }
                    WindowEvent::Focused(true) => {
                        if is_home { crate::home::home_focus(true); }
                        if let Some((ref owner,_))=mid { offer_clipboard(owner); }
                        let front = sid.clone().or_else(|| mid.as_ref().map(|(owner, _)| owner.clone()));
                        *FRONT_SESSION.lock().unwrap() = front;
                        if let Some(id) = sid {
                            offer_clipboard(&id);
                        }
                    }
                    WindowEvent::Focused(false) if is_home => crate::home::home_focus(false),
                    WindowEvent::Focused(false) if sid.is_some() || mid.is_some() => *FRONT_SESSION.lock().unwrap() = None,
                    WindowEvent::Resized(_) => {
                        page_keeps_keyboard(window_id);
                        if let Some(id) = sid { tell_full(&id) }
                    }
                    WindowEvent::ThemeChanged(_) if is_home => send(json!({"type": "system_theme", "dark": system_dark()})),
                    _ => {}
                }
            }
            _ => {}
        }
        flush(target);
    });
}

#[cfg(test)]
mod apple_screen_sharing_tests {
    use super::apple_screen_sharing_url;
    #[test]
    fn urls_keep_ports_ipv6_and_encoded_usernames_without_passwords() {
        assert_eq!(apple_screen_sharing_url("mac.local", "june").unwrap(), "vnc://june@mac.local:5900");
        assert_eq!(apple_screen_sharing_url("mac.local:5901", "a:b@한글").unwrap(), "vnc://a%3Ab%40%ED%95%9C%EA%B8%80@mac.local:5901");
        assert_eq!(apple_screen_sharing_url("[fe80::1%en0]:5902", "").unwrap(), "vnc://[fe80::1%25en0]:5902");
        assert_eq!(apple_screen_sharing_url("::1", "").unwrap(), "vnc://[::1]:5900");
        for address in ["", "mac/path", "user:password@mac", "mac?x", "mac#x", "mac\n--args", "https://mac", "mac:0", "mac:no", "mac:65536", "[::1]oops", "[::1]:bad"] {
            assert!(apple_screen_sharing_url(address, "user").is_err(), "accepted {address}");
        }
    }
}

/// The Dock's Quit, logging out and AppleScript `quit` reach the app as the Apple Event
/// kAEQuitApplication. AppKit's own handler terminates at once (tao answers no
/// applicationShouldTerminate:), so a handler of ours takes that event (public
/// NSAppleEventManager API; tao's delegate is not touched) and asks like ⌘Q does.
mod quit_event {
    use objc2::rc::Retained;
    use objc2::runtime::{AnyObject, NSObject};
    use objc2::{define_class, msg_send, sel, AnyThread, ClassType};

    define_class!(
        #[unsafe(super(NSObject))]
        #[name = "ItdaQuitEventHandler"]
        struct Handler;
        impl Handler {
            #[unsafe(method(handleQuit:withReplyEvent:))]
            fn handle_quit(&self, _event: &AnyObject, reply: &AnyObject) {
                // Not ending now (asked, or transfers being stopped): the sender (logout,
                // AppleScript) is told the quit was cancelled, userCanceledErr. A quit the
                // person then confirms is their own.
                if !super::super::request_quit(super::super::QuitReason::User) {
                    unsafe {
                        let code: *mut AnyObject = msg_send![objc2::class!(NSAppleEventDescriptor), descriptorWithInt32: USER_CANCELED];
                        if let Some(code) = code.as_ref() {
                            let _: () = msg_send![reply, setParamDescriptor: code, forKeyword: KEY_ERROR_NUMBER];
                        }
                    }
                }
            }
        }
    );

    const AEVT: u32 = u32::from_be_bytes(*b"aevt");
    const KEY_ERROR_NUMBER: u32 = u32::from_be_bytes(*b"errn");
    const USER_CANCELED: i32 = -128;
    const QUIT: u32 = u32::from_be_bytes(*b"quit");

    pub fn install() {
        let handler: Retained<Handler> = unsafe { msg_send![Handler::alloc(), init] };
        unsafe {
            let manager: *mut AnyObject = msg_send![objc2::class!(NSAppleEventManager), sharedAppleEventManager];
            let Some(manager) = manager.as_ref() else { return };
            let _: () = msg_send![manager, setEventHandler: &*handler, andSelector: sel!(handleQuit:withReplyEvent:), forEventClass: AEVT, andEventID: QUIT];
        }
        // The manager doesn't retain its handler: kept for the app's life.
        std::mem::forget(handler);
        let _ = Handler::class();
    }
}

pub fn eval_files(owner: &str, js: &str) {
    if owner == "home" { with_home(|p| { let _ = p.view.evaluate_script(js); }); }
    else { FILE_PANES.with(|all| { if let Some(p) = all.borrow().get(owner) { let _ = p.view.evaluate_script(js); } }); }
}
