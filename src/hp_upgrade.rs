//! "고성능 모드": from a normal (Apple Screen Sharing) connection to a Mac, set up Itda's own
//! high-performance sharing on that Mac over SSH, so the session can move to it.
//!
//! On the Mac, as the person logged in at its screen: install (or update) Itda from the
//! release matching this one (checked against the release's SHA256SUMS) or from a given app
//! bundle, turn high-performance sharing on (a marker in Itda's data folder), (re)start Itda
//! hidden, and wait until it listens. The macOS permission prompts it raises appear on that
//! Mac's screen, which the person sees and answers through the connection they already have.
use crate::tunnel::{ssh_command, SshCfg};
use std::io::{self, Read, Write};
use std::path::PathBuf;
use std::process::Stdio;
use std::time::Duration;

/// Where the Itda for the remote Mac comes from.
pub enum Source {
    /// The GitHub release of this version.
    Release(String),
    /// A local Itda.app zip (development and tests).
    Bundle(PathBuf),
}

#[derive(Debug, Default, PartialEq)]
pub struct Ready {
    pub port: u16,
    pub password: String,
    /// Screen Recording / Accessibility granted on the Mac.
    pub screen: bool,
    pub access: bool,
    /// Version installed by this run (None: the Mac already had a good one).
    pub installed: Option<String>,
    pub helper_error: Option<String>,
}

/// SSH to this Mac: its SSH settings, else the file connection's account, else the Mac
/// account it signs in with (the same password works for Remote Login).
/// `pass`: the connection's password (saved, or typed for it and not saved).
pub fn ssh_cfg_with(host: &crate::store::Host, login: &crate::store::Login, pass: String) -> SshCfg {
    let (h, _) = crate::tunnel::split_host(&host.host, 5900);
    let user = [&host.ssh.user, &host.files.user, &login.user].into_iter().find(|u| !u.is_empty()).cloned().unwrap_or_default();
    SshCfg {
        host: if host.files.host.is_empty() { h } else { host.files.host.clone() },
        port: host.hp_ssh_port(),
        user,
        pass,
        vnc_port: if host.hp.port == 0 { crate::host_mac_port() } else { host.hp.port },
        key: login.ssh_key.clone(),
        key_pass: login.key_pass.clone().unwrap_or_default(),
        key_alias: if host.files.host.is_empty() { host.key_alias.clone() } else { String::new() },
    }
}

/// An alternate address may supply the high-performance endpoint for the selected profile
/// when both profiles name the same login. The caller supplies the selected profile's credentials.
pub fn alias_route(
    selected: &crate::store::Host,
    candidate: &crate::store::Host,
    login: &crate::store::Login,
) -> bool {
    // A retained port with high-performance disabled is an explicit off choice.
    if selected.hp.port != 0 || selected.id == candidate.id || selected.account != candidate.account || login.user.is_empty() {
        return false;
    }
    if selected.account.is_empty() && (selected.user != login.user || candidate.user != login.user) {
        return false;
    }
    candidate.files.host.is_empty()
        && ssh_cfg_with(selected, login, String::new()).user == ssh_cfg_with(candidate, login, String::new()).user
}

pub fn alternate_route<'a>(
    selected: &crate::store::Host,
    hosts: &'a [crate::store::Host],
    login: &crate::store::Login,
) -> Option<&'a crate::store::Host> {
    if selected.hp.on {
        return None;
    }
    hosts.iter().find(|candidate| {
        alias_route(selected, candidate, login) && selected.hp_route(std::slice::from_ref(candidate)).is_some()
    })
}

/// A borrowed route must verify the SSH server key already recorded for that address.
pub fn require_known_host(route: &mut crate::store::Host) {
    if route.key_alias.is_empty() {
        route.key_alias = crate::tunnel::split_host(&route.host, 5900).0;
    }
}

/// Keychain id of a host's high-performance sharing password.
pub fn password_key(id: &str) -> String {
    format!("hp-{id}")
}

/// What a Mac's high-performance sharing answers while its screen is locked (the viewer then
/// gets Screen Sharing, where it can be unlocked). Matched by the connecting side.
/// Protocol text, not translated: viewers of every version match these exact words.
pub const SCREEN_LOCKED: &str = "화면이 잠겨 있어 고성능 모드로 보여 줄 수 없습니다";
/// Its refusal while another user's session has the screen (fast user switching).
pub const OTHER_USER: &str = "다른 사용자가 이 Mac 화면을 쓰고 있어 고성능 모드로 보여 줄 수 없습니다";

const RELEASES: &str = "https://github.com/jiunbae/itda/releases/download";
const BUNDLE_ID: &str = "dev.jiun.itda";
/// Sets `bg` for `open`: Itda from 0.9.20 starts in the background when asked to (only the
/// permission helper shows); older ones would reject the argument.
const BACKGROUND: &str = r#"case "$(defaults read "$app/Contents/Info" CFBundleShortVersionString 2>/dev/null)" in 0.[0-8].*|0.9.[0-9]|0.9.1[0-9]|"") bg="" ;; *) bg="--args --background" ;; esac"#;

/// Start Itda's high-performance sharing on a Mac where it is switched on but Itda isn't
/// running (quit, or the Mac restarted): in the background, without a window. Changes nothing
/// when sharing is off there or the screen belongs to another account.
pub fn start_sharing(cfg: &SshCfg) -> io::Result<()> {
    let port = if cfg.vnc_port == 0 { crate::host_mac_port() } else { cfg.vnc_port };
    run(cfg, &format!(r#"
set -e
[ "$(stat -f%Su /dev/console)" = root ] && {{ echo 'error=login-window'; exit 3; }}
[ "$(id -un)" = "$(stat -f%Su /dev/console)" ] || {{ echo 'error=not-console'; exit 3; }}
[ -f "$HOME/Library/Application Support/Itda/hp-sharing" ] || {{ echo 'error=sharing-off'; exit 3; }}
app=""
for a in /Applications/Itda.app "$HOME/Applications/Itda.app"; do [ -d "$a" ] && {{ app=$a; break; }}; done
[ -n "$app" ] || {{ echo 'error=not-installed'; exit 5; }}
pgrep -f "$app/Contents/MacOS/" >/dev/null && {{ echo 'error=not-responding'; exit 6; }}
{BACKGROUND}
open -g -j "$app" $bg
for i in $(seq 1 40); do nc -z -w 1 127.0.0.1 {port} 2>/dev/null && exit 0; sleep 0.5; done
echo 'error=not-started'; exit 6
"#), None).map(|_| ())
}

/// Run `script` with bash on the Mac, returning stdout; with `upload`, the script is
/// instead the remote command and `upload` is its stdin (e.g. `cat > file`).
fn run(cfg: &SshCfg, script: &str, upload: Option<&mut dyn Read>) -> io::Result<String> {
    let mut cmd = ssh_command(cfg)?;
    cmd.args(["-o", "ControlMaster=no", "-o", "ControlPath=none"]);
    cmd.arg(crate::tunnel::ssh_target(cfg)?).arg(if upload.is_some() { script } else { "/bin/bash -s" });
    let mut child = cmd.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn()?;
    {
        let mut stdin = child.stdin.take().unwrap();
        match upload {
            Some(input) => {
                io::copy(input, &mut stdin)?;
            }
            None => stdin.write_all(script.as_bytes())?,
        }
    }
    let out = child.wait_with_output()?;
    let text = String::from_utf8_lossy(&out.stdout).into_owned();
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr);
        let error = crate::tunnel::classify(&err);
        let kind = crate::rfb::classify(&error);
        if crate::tunnel::is_auth_failure(kind) || matches!(kind, "ssh_hostkey" | "ssh_unknown_key" | "ssh_unconfirmed") {
            return Err(error);
        }
        let why = text.lines().chain(err.lines()).rev().find(|l| l.starts_with("error=")).map(|l| script_error(l.trim_start_matches("error=")));
        return Err(io::Error::other(why.unwrap_or_else(|| tr!("hp.remoteFailed", error = err.trim()))));
    }
    Ok(text)
}

/// The person's words for a script's `error=` code (`code` or `code value`).
fn script_error(line: &str) -> String {
    let (code, value) = line.split_once(' ').unwrap_or((line, ""));
    match code {
        "not-console" => tr!("hp.notConsole").into(),
        "login-window" => tr!("hp.loginWindow").into(),
        "sharing-off" => tr!("hp.sharingOff").into(),
        "not-installed" => tr!("hp.notInstalled").into(),
        "not-responding" => tr!("hp.notResponding").into(),
        "not-started" => tr!("hp.notStarted").into(),
        "connect-console" => tr!("hp.connectConsole").into(),
        "remote-not-installed" => tr!("hp.remoteNotInstalled").into(),
        "not-mac" => tr!("hp.notMac").into(),
        "console-user" => tr!("hp.consoleUser", user = value),
        "install-failed" => tr!("hp.installFailed").into(),
        "bad-bundle" => tr!("hp.badBundle").into(),
        "download-failed" => tr!("hp.downloadFailed").into(),
        "checksum" => tr!("hp.checksum").into(),
        _ => line.to_string(),
    }
}

fn field<'a>(text: &'a str, key: &str) -> Option<&'a str> {
    text.lines().find_map(|l| l.strip_prefix(key)?.strip_prefix('=')).map(str::trim)
}

fn version_at_least(v: &str, min: &str) -> bool {
    let p = |s: &str| s.split('.').map(|x| x.parse::<u32>().unwrap_or(0)).collect::<Vec<_>>();
    p(v) >= p(min)
}

/// The first Itda version that has high-performance sharing.
pub const MIN_VERSION: &str = env!("CARGO_PKG_VERSION");

/// Shell-quote for bash.
fn q(s: &str) -> String {
    format!("'{}'", s.replace('\'', r"'\''"))
}

/// Permission reports are trusted only while a live server is updating them.
#[derive(Debug, PartialEq)]
pub struct Status {
    pub screen: bool,
    pub access: bool,
    pub running: bool,
    /// What its capture serves: "native" or "points" ("" from an Itda before the option).
    pub quality: String,
    /// The setting the remote Mac will use for its next capture.
    pub quality_selected: Option<&'static str>,
    pub quality_active: bool,
    /// It takes Mac screen actions as Itda's own keysyms (1.0.2+).
    pub actions: bool,
    pub capture: (u32, u32),
    /// Its curtain is up; None from an Itda without it.
    pub curtain: Option<bool>,
    /// Why its last curtain request failed: "capture" or "input" (else "").
    pub curtain_error: String,
}
/// The picture that Mac's Itda serves from its next capture: native (Retina) pixels, or points.
pub fn set_quality(cfg: &SshCfg, native: bool) -> io::Result<()> {
    let write = if native { r#"echo native > "$data/hp-quality""# } else { r#"rm -f "$data/hp-quality""# };
    run(cfg, &format!("set -e\ndata=\"$HOME/Library/Application Support/Itda\"\nmkdir -p \"$data\"\n{write}\n"), None).map(|_| ())
}

/// Cover that Mac's screens while viewers are connected (the screen locks when they leave),
/// or uncover them. Its Itda forgets the request when no viewer is left.
pub fn set_curtain(cfg: &SshCfg, on: bool) -> io::Result<()> {
    let write = if on { r#"echo on > "$data/hp-curtain""# } else { r#"rm -f "$data/hp-curtain""# };
    run(cfg, &format!("set -e\ndata=\"$HOME/Library/Application Support/Itda\"\nmkdir -p \"$data\"\n{write}\n"), None).map(|_| ())
}

pub fn status(cfg: &SshCfg) -> io::Result<Status> {
    let port=if cfg.vnc_port==0 {crate::host_mac_port()} else {cfg.vnc_port};
    let out = run(cfg, &format!(r#"
p="$HOME/Library/Application Support/Itda/hp-status"
cat "$p" 2>/dev/null || true
if [ "$(cat "${{p%/*}}/hp-quality" 2>/dev/null)" = native ]; then echo selected=native; else echo selected=points; fi
age=$(( $(date +%s) - $(stat -f%m "$p" 2>/dev/null || echo 0) ))
if [ "$age" -ge 0 ] && [ "$age" -le 15 ] && lsof -nP -a -c itda -iTCP:{port} -sTCP:LISTEN -t >/dev/null 2>&1; then echo running=1; else echo running=0; fi
"#), None)?;
    Ok(parse_status(&out))
}

fn parse_status(out: &str) -> Status {
    let yes = |k: &str| out.split_whitespace().any(|p| p == format!("{k}=1"));
    let val = |k: &str| out.split_whitespace().find_map(|p| p.strip_prefix(k)?.strip_prefix('=')).unwrap_or("");
    let quality = Some(val("quality")).filter(|q| matches!(*q, "native" | "points")).unwrap_or("").to_string();
    let quality_selected = match (quality.as_str(), val("selected")) {
        ("", _) => None, // Old remote server does not report or support quality.
        (_, "native") => Some("native"),
        (_, "points") => Some("points"),
        _ => None,
    };
    Status {
        screen: yes("screen"), access: yes("access"), running: yes("running"),
        quality, quality_selected, quality_active: yes("quality_active"), actions: yes("actions"),
        capture: (val("capture_width").parse().unwrap_or(0), val("capture_height").parse().unwrap_or(0)),
        curtain: out.split_whitespace().any(|p| p.starts_with("curtain=")).then(|| yes("curtain")),
        curtain_error: val("curtain_error").to_string(),
    }
}

#[test]
fn capture_quality_and_next_choice_are_independent() {
    let capture = parse_status("quality=native quality_active=1 selected=points capture_width=2880 capture_height=1800");
    assert_eq!(capture.quality, "native");
    assert_eq!(capture.quality_selected, Some("points"));
    assert_eq!(capture.capture, (2880, 1800));
    assert_eq!(parse_status("screen=1 selected=native").quality_selected, None);
}

/// The guide and system settings open on the remote Mac, never on the viewer's computer.
pub fn show_permissions(cfg: &SshCfg, permission: Option<&str>) -> io::Result<()> {
    let suffix=match permission {None=>"",Some("screen")=>"/screen",Some("access")=>"/access",_=>return Err(io::Error::other(tr!("hp.badPermission")))};
    run(cfg,&format!(r#"
set -e
[ "$(stat -f%Su /dev/console)" = root ] && {{ echo 'error=login-window'; exit 3; }}
[ "$(id -un)" = "$(stat -f%Su /dev/console)" ] || {{ echo 'error=connect-console'; exit 3; }}
app=""
for a in /Applications/Itda.app "$HOME/Applications/Itda.app"; do [ -d "$a" ] && {{ app=$a; break; }}; done
[ -n "$app" ] || {{ echo 'error=remote-not-installed'; exit 5; }}
# (Started here if it isn't running: then only its helper shows, not the home window.)
{BACKGROUND}
if pgrep -f "$app/Contents/MacOS/" >/dev/null; then open -a "$app" 'itda://permissions{suffix}'; else open -a "$app" 'itda://permissions{suffix}' $bg; fi
"#),None).map(|_|())
}

/// Copy the unpacked app ($T/x/Itda.app) into $dest under another name and check it there,
/// while the installed one still runs: a full disk or a damaged copy stops here.
const INSTALL_COPY: &str = r#"new="$dest/.itda-hp-new.$$" old="$dest/Itda.app.old"
trap 'rm -rf "$new" "$T"' EXIT
failed() { echo "error=install-failed"; exit 4; }
ditto "$T/x/Itda.app" "$new" || failed
codesign --verify --deep --strict "$new" 2>/dev/null || failed"#;
/// Then two renames. The old backup goes only when an installed app takes its place: after an
/// install cut short it may be the only good copy, and it comes back if the new one can't go in.
const INSTALL_SWAP: &str = r#"if [ -d "$dest/Itda.app" ]; then
  rm -rf "$old" || failed
  mv "$dest/Itda.app" "$old" || failed
fi
if ! mv "$new" "$dest/Itda.app"; then
  if [ -d "$old" ]; then mv "$old" "$dest/Itda.app" || true; fi
  failed
fi
rm -rf "$old" || true"#;

/// `quit_itda <app>`: asks first, and doesn't wait on one that is frozen (it neither answers nor
/// takes an ordinary signal).
const QUIT: &str = r#"quit_itda() {
  gone() { for _ in $(seq 1 "$1"); do pgrep -f "$2/Contents/MacOS/" >/dev/null || return 0; sleep 0.5; done; return 1; }
  gone 1 "$1" && return 0
  osascript -e 'tell application id "dev.jiun.itda" to quit' >/dev/null 2>&1 & ask=$!
  gone 10 "$1" && return 0
  kill "$ask" 2>/dev/null || true
  pkill -f "$1/Contents/MacOS/" || true
  gone 6 "$1" && return 0
  pkill -9 -f "$1/Contents/MacOS/" || true
  gone 6 "$1" || true
}"#;

pub fn upgrade(cfg: &SshCfg, source: &Source, progress: &dyn Fn(&str)) -> io::Result<Ready> {
    progress(tr!("hp.stage.checking"));
    let probe = run(cfg, &format!(r#"
set -e
[ "$(uname -s)" = Darwin ] || {{ echo "error=not-mac"; exit 3; }}
[ "$(stat -f%Su /dev/console)" = root ] && {{ echo 'error=login-window'; exit 3; }}
me=$(id -un); console=$(stat -f%Su /dev/console)
[ "$me" = "$console" ] || {{ echo "error=console-user $console"; exit 3; }}
app=""
for a in /Applications/Itda.app "$HOME/Applications/Itda.app"; do [ -d "$a" ] && {{ app=$a; break; }}; done
echo "app=$app"
[ -n "$app" ] && echo "ver=$(defaults read "$app/Contents/Info" CFBundleShortVersionString 2>/dev/null)"
echo "arch=$(uname -m)"
echo "macos=$(sw_vers -productVersion)"
"#), None)?;
    let version = field(&probe, "macos").ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, tr!("hp.noMacosVersion")))?;
    if !crate::capture_support::macos_version_supported(version) {
        return Err(io::Error::new(io::ErrorKind::Unsupported, tr!("hp.macosTooOld", version = version)));
    }
    let have = field(&probe, "ver").filter(|v| !v.is_empty());
    let mut ready = Ready::default();
    let need = match (have, source) {
        (_, Source::Bundle(_)) => true,
        (Some(v), _) => !version_at_least(v, MIN_VERSION),
        (None, _) => true,
    };
    if need {
        progress(tr!("hp.stage.installing"));
        // Install into /Applications when that's writable here, else ~/Applications; quit a
        // running Itda first so the new one replaces it.
        let install = format!(r#"
set -e
T=$(mktemp -d /tmp/itda-hp.XXXX)
{fetch}
ditto -x -k "$T/Itda.zip" "$T/x"
[ -d "$T/x/Itda.app" ] || {{ echo "error=bad-bundle"; exit 4; }}
dest=/Applications
[ -w /Applications ] || {{ dest="$HOME/Applications"; mkdir -p "$dest"; }}
[ -n {app} ] && dest=$(dirname {app})
{INSTALL_COPY}
{QUIT}
quit_itda "$dest/Itda.app"
{INSTALL_SWAP}
echo "installed=$(defaults read "$dest/Itda.app/Contents/Info" CFBundleShortVersionString)"
"#,
            app = q(field(&probe, "app").unwrap_or("")),
            fetch = match source {
                Source::Release(v) => format!(
                    r#"curl -fsSL {zip} -o "$T/Itda.zip" || {{ echo "error=download-failed"; exit 4; }}
want=$(curl -fsSL {sums} | awk '$2=="Itda-macos-universal.zip"{{print $1}}')
got=$(shasum -a 256 "$T/Itda.zip" | cut -c1-64)
[ -n "$want" ] && [ "$want" = "$got" ] || {{ echo "error=checksum"; exit 4; }}"#,
                    zip = q(&format!("{RELEASES}/v{v}/Itda-macos-universal.zip")),
                    sums = q(&format!("{RELEASES}/v{v}/SHA256SUMS.txt"))
                ),
                // Uploaded just before (see below).
                Source::Bundle(_) => r#"mv /tmp/itda-hp-upload.zip "$T/Itda.zip""#.to_string(),
            }
        );
        if let Source::Bundle(p) = source {
            run(cfg, "umask 077; cat > /tmp/itda-hp-upload.zip", Some(&mut std::fs::File::open(p)?))?;
        }
        let out = run(cfg, &install, None)?;
        ready.installed = field(&out, "installed").map(str::to_string);
    }
    progress(tr!("hp.stage.starting"));
    let out = run(cfg, &format!(r#"
set -e
data="$HOME/Library/Application Support/Itda"
mkdir -p "$data"; echo 1 > "$data/hp-sharing"; since=$(mktemp /tmp/itda-hp-since.XXXX)
app=""
for a in /Applications/Itda.app "$HOME/Applications/Itda.app"; do [ -d "$a" ] && {{ app=$a; break; }}; done
[ -n "$app" ] || {{ echo "error=not-installed"; exit 5; }}
{QUIT}
# A running Itda started before the switch doesn't serve yet, and a frozen one takes connections
# but no longer writes its status (every 2 s): restart it, hidden.
if ! nc -z 127.0.0.1 5910 2>/dev/null || [ -z "$(find "$data/hp-status" -mtime -30s 2>/dev/null)" ]; then quit_itda "$app"; fi
{BACKGROUND}
pgrep -f "$app/Contents/MacOS/" >/dev/null || open -g -j "$app" $bg
# A status written after this point: the serving Itda is alive (it rewrites it every 2 s).
for i in $(seq 1 60); do [ "$data/hp-status" -nt "$since" ] && [ -f "$data/hp-password" ] && nc -z -w 1 127.0.0.1 5910 2>/dev/null && break; sleep 0.5; done
[ "$data/hp-status" -nt "$since" ] && nc -z -w 1 127.0.0.1 5910 2>/dev/null || {{ rm -f "$since"; echo "error=not-started"; exit 6; }}
rm -f "$since"
cat "$data/hp-status"
echo "password=$(cat "$data/hp-password")"
"#), None)?;
    let status = out.lines().find(|l| l.starts_with("screen=")).unwrap_or("");
    let kv = |k: &str| status.split_whitespace().find_map(|p| p.strip_prefix(k)?.strip_prefix('=')).unwrap_or("");
    ready.screen = kv("screen") == "1";
    ready.access = kv("access") == "1";
    ready.port = kv("port").parse().unwrap_or(crate::host_mac_port());
    ready.password = field(&out, "password").unwrap_or("").to_string();
    if ready.password.len() < 6 {
        return Err(io::Error::other(tr!("hp.noPassword")));
    }
    if !ready.screen || !ready.access { ready.helper_error=show_permissions(cfg,None).err().map(|e|e.to_string()); }
    std::thread::sleep(Duration::from_millis(200));
    Ok(ready)
}

#[cfg(test)]
mod tests {
    #[test]
    fn alternate_high_performance_route_keeps_the_selected_login() {
        use crate::store::{Host, Login};
        let mut selected = Host { id: "lan".into(), user: "alex".into(), ..Default::default() };
        let login = Login { user: "alex".into(), ..Default::default() };
        let mut alternate = Host { id: "dns".into(), user: "alex".into(), ..Default::default() };
        assert!(super::alias_route(&selected, &alternate, &login));
        alternate.user = "pat".into();
        assert!(!super::alias_route(&selected, &alternate, &login));
        alternate.user = "alex".into();
        alternate.account = "another".into();
        assert!(!super::alias_route(&selected, &alternate, &login));
        alternate.account.clear();
        alternate.ssh.user = "pat".into();
        assert!(!super::alias_route(&selected, &alternate, &login));
        alternate.ssh.user.clear();
        alternate.files.host = "unrelated.example".into();
        assert!(!super::alias_route(&selected, &alternate, &login));
        alternate.files.host.clear();
        selected.hp.port = 5910;
        assert!(!super::alias_route(&selected, &alternate, &login));
    }

    use super::*;

    /// Read-only live status diagnostic; never installs, restarts, or requests permissions.
    #[test]
    #[ignore]
    fn read_existing_status() {
        let spec=std::env::var("ITDA_HP_TEST_HOST").expect("ITDA_HP_TEST_HOST");
        let (user,host)=spec.split_once('@').expect("user@ssh-alias");
        let cfg=SshCfg{host:host.into(),port:22,user:user.into(),pass:String::new(),vnc_port:crate::host_mac_port(),key:String::new(),key_pass:String::new(),key_alias:String::new()};
        println!("{:?}",status(&cfg).expect("read-only status"));
    }

    /// A frozen app is gone in seconds, an app elsewhere is left alone.
    #[cfg(target_os = "macos")]
    #[test]
    fn a_frozen_itda_can_be_quit() {
        use std::process::Command;
        assert!(QUIT.contains(&format!("\"{BUNDLE_ID}\"")));
        let script = QUIT.replace(BUNDLE_ID, "test.itda.none"); // (never the Itda in use here)
        let root = std::env::temp_dir().join(format!("itda-hp-quit-test-{}", crate::store::new_id()));
        let start = |name: &str| {
            let bin = root.join(name).join("Contents/MacOS/itda");
            std::fs::create_dir_all(bin.parent().unwrap()).unwrap();
            std::fs::copy("/bin/sleep", &bin).unwrap();
            assert!(Command::new("/usr/bin/codesign").args(["--force", "--sign", "-"]).arg(&bin).stderr(Stdio::null()).status().unwrap().success());
            Command::new(&bin).arg("60").spawn().unwrap()
        };
        let (mut frozen, mut other) = (start("Frozen.app"), start("Other.app"));
        assert!(Command::new("/bin/kill").args(["-STOP", &frozen.id().to_string()]).status().unwrap().success());
        let mut quit = Command::new("/bin/bash").args(["-c", &format!("set -e\n{script}\nquit_itda \"$1\"\necho went on"), "-"]).arg(root.join("Frozen.app")).stdout(Stdio::piped()).spawn().unwrap();
        // (Waited for at once: an ended child of this test still counts as there until it is.)
        let at = std::time::Instant::now();
        let ended = frozen.wait().unwrap();
        let took = at.elapsed();
        let left = other.try_wait().unwrap().is_none();
        let _ = (other.kill(), other.wait());
        let mut said = String::new();
        quit.stdout.take().unwrap().read_to_string(&mut said).unwrap();
        assert!(quit.wait().unwrap().success() && said.contains("went on"));
        std::fs::remove_dir_all(&root).unwrap();
        assert!(!ended.success() && left && took < Duration::from_secs(30), "{ended} {left} {took:?}");
    }

    /// The remote install's file steps on scratch bundles (nothing is quit or launched).
    #[cfg(target_os = "macos")]
    #[test]
    fn a_failed_remote_install_keeps_the_working_app() {
        use std::{fs, path::{Path, PathBuf}, process::Command};
        let root = std::env::temp_dir().join(format!("itda-hp-install-test-{}", crate::store::new_id()));
        let bundle = |at: PathBuf, who: &str| {
            fs::create_dir_all(at.join("Contents/MacOS")).unwrap();
            fs::copy("/usr/bin/true", at.join("Contents/MacOS/itda")).unwrap();
            fs::write(at.join("Contents/Info.plist"), "<plist version=\"1.0\"><dict><key>CFBundleExecutable</key><string>itda</string><key>CFBundleIdentifier</key><string>test.itda</string></dict></plist>").unwrap();
            fs::create_dir_all(at.join("Contents/Resources")).unwrap();
            fs::write(at.join("Contents/Resources/who"), who).unwrap();
            assert!(Command::new("/usr/bin/codesign").args(["--force", "--sign", "-"]).arg(&at).stderr(Stdio::null()).status().unwrap().success());
        };
        let who = |app: PathBuf| fs::read_to_string(app.join("Contents/Resources/who")).unwrap_or_default();
        let run = |case: &str, setup: &dyn Fn(&Path)| {
            let d = root.join(case);
            bundle(d.join("Itda.app"), "current");
            bundle(d.join("T/x/Itda.app"), "new");
            setup(&d);
            let script = format!("set -e\n{INSTALL_COPY}\n{INSTALL_SWAP}\necho installed=1");
            let out = Command::new("/bin/bash").args(["-c", &script]).env("T", d.join("T")).env("dest", &d).output().unwrap();
            let left = fs::read_dir(&d).unwrap().filter(|e| e.as_ref().unwrap().file_name() != "Itda.app").count();
            (out.status.success(), String::from_utf8_lossy(&out.stdout).trim().to_string(), who(d.join("Itda.app")), left)
        };
        assert_eq!(run("normal", &|_| {}), (true, "installed=1".into(), "new".into(), 0));
        let failed = (false, "error=install-failed".to_string(), "current".to_string(), 0);
        assert_eq!(run("copy", &|d| fs::remove_dir_all(d.join("T/x/Itda.app")).unwrap()), failed);
        assert_eq!(run("damaged", &|d| fs::write(d.join("T/x/Itda.app/Contents/Resources/who"), "changed").unwrap()), failed);
        // Cut short earlier: only the backup is left. A failing retry must not delete it.
        let (ok, _, _, left) = run("backup", &|d| {
            fs::rename(d.join("Itda.app"), d.join("Itda.app.old")).unwrap();
            fs::remove_dir_all(d.join("T/x/Itda.app")).unwrap();
        });
        assert!(!ok && left == 1 && who(root.join("backup/Itda.app.old")) == "current", "the retry deleted the only good copy");
        fs::remove_dir_all(&root).unwrap();
        assert!(!script_error("install-failed").contains("install-failed"));
    }

    #[test]
    fn versions_and_fields() {
        assert!(version_at_least("0.10.0", "0.9.6"));
        assert!(!version_at_least("0.9.5", "0.9.6"));
        assert!(version_at_least("0.9.6", "0.9.6"));
        assert_eq!(field("a=1\napp=/Applications/Itda.app\nver=0.9.6\n", "ver"), Some("0.9.6"));
        assert_eq!(q("it's"), r"'it'\''s'");
    }

    /// Against a real Mac over SSH: ITDA_HP_TEST_HOST=user@host, ITDA_HP_TEST_BUNDLE=Itda.zip.
    #[test]
    #[ignore]
    fn upgrade_a_real_mac() {
        let spec = std::env::var("ITDA_HP_TEST_HOST").expect("ITDA_HP_TEST_HOST");
        let (user, host) = spec.split_once('@').unwrap();
        let cfg = SshCfg { host: host.into(), port: 22, user: user.into(), pass: String::new(), vnc_port: 5900, key: String::new(), key_pass: String::new(), key_alias: String::new() };
        let source = match std::env::var("ITDA_HP_TEST_BUNDLE") {
            Ok(p) => Source::Bundle(p.into()),
            Err(_) => Source::Release(env!("CARGO_PKG_VERSION").into()),
        };
        let r = upgrade(&cfg, &source, &|s| println!("progress: {s}")).unwrap();
        let (password, r_screen) = (r.password.clone(), r.screen);
        println!("{:?}", Ready { password: "<hidden>".into(), ..r });

        // Then the viewer's way in: the gateway's SSH tunnel + VNC password, asking for H.264.
        use std::io::{Read, Write};
        let host = crate::store::Host { id: format!("hp-test-{}", crate::store::new_id()), host: host.into(), os: "mac".into(), ssh: crate::store::Ssh { on: false, user: user.into(), port: 0 }, hp: crate::store::Hp { on: true, port: 0, native: false, curtain: false }, ..Default::default() };
        crate::store::set_password(&password_key(&host.id), Some(&password));
        let opened = crate::gateway::open_hp(&host, &crate::store::Login::default(), "");
        crate::store::set_password(&password_key(&host.id), None);
        if !r_screen {
            // Until Screen Recording is allowed there, it refuses (the viewer stays on Screen Sharing).
            let e = opened.err().expect("must refuse without Screen Recording");
            assert!(e.to_string().contains("Screen Recording"), "{e}");
            return;
        }
        let (_tunnel, raw) = opened.expect("open_hp");
        let (mut r, mut w) = (raw.reader, raw.writer);
        println!("server init {}x{} {:?}", raw.width, raw.height, raw.name);
        let mut m = vec![2, 0, 0, 2];
        for e in [50i32, 16] {
            m.extend_from_slice(&e.to_be_bytes());
        }
        m.extend_from_slice(&[3, 0, 0, 0, 0, 0]);
        m.extend_from_slice(&raw.width.to_be_bytes());
        m.extend_from_slice(&raw.height.to_be_bytes());
        w.write_all(&m).unwrap();
        let mut hdr = [0u8; 4 + 12];
        r.read_exact(&mut hdr).unwrap();
        let enc = i32::from_be_bytes([hdr[12], hdr[13], hdr[14], hdr[15]]);
        println!("first rectangle encoding {enc}");
        assert_eq!((hdr[0], enc), (0, 50), "the first update should be H.264");
    }
}
