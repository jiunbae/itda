//! Whether Windows Firewall keeps other devices from reaching this app.
//!
//! The first time a program listens, Windows blocks it with rules for its file, and asks. "Cancel",
//! or a question nobody saw, leaves the rules, and it never asks again: the web viewer looks on,
//! and a phone only times out. Any user may read the rules.

use std::ptr::null_mut;
use windows::Win32::NetworkManagement::WindowsFirewall::{INetFwPolicy2, NetFwPolicy2, NET_FW_PROFILE_TYPE2};
use windows::Win32::System::Com::{CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED};
use windows_sys::Win32::System::Registry::{RegCloseKey, RegEnumValueW, RegOpenKeyExW, HKEY_LOCAL_MACHINE, KEY_READ, REG_SZ};

const RULES: &str = r"SYSTEM\CurrentControlSet\Services\SharedAccess\Parameters\FirewallPolicy\FirewallRules";
/// The kinds of network: their bit in the policy, and their name in a rule.
const KINDS: [(i32, &str); 3] = [(1, "Domain"), (2, "Private"), (4, "Public")];

/// Does this rule (`v2.10|Action=Block|Active=TRUE|Dir=In|Protocol=6|Profile=Public|App=C:\…|…`)
/// block incoming TCP to `exe` at `port`, on a network of this kind?
fn blocks(rule: &str, exe: &str, port: u16, kind: &str) -> bool {
    let all = |key: &str| rule.split('|').filter_map(|f| f.split_once('=')).filter(|(k, _)| *k == key).map(|(_, v)| v.to_string()).collect::<Vec<_>>();
    let is = |key: &str, v: &str| all(key).iter().any(|x| x.eq_ignore_ascii_case(v));
    // (Without these fields a rule is for every protocol, port and network.)
    let any = |key: &str, ok: &dyn Fn(&str) -> bool| { let v = all(key); v.is_empty() || v.iter().any(|x| ok(x)) };
    let ports = |v: &str| match v.split_once('-') {
        Some((a, b)) => a.parse().is_ok_and(|a: u16| a <= port) && b.parse().is_ok_and(|b: u16| port <= b),
        None => v.parse() == Ok(port),
    };
    is("Action", "Block") && is("Active", "TRUE") && is("Dir", "In")
        && all("App").iter().any(|a| a.to_lowercase() == exe.to_lowercase())
        && any("Protocol", &|v| v == "6") && any("LPort", &ports) && any("Profile", &|v| v.eq_ignore_ascii_case(kind))
        // For some devices only: someone's own choice.
        && !rule.split('|').any(|f| f.starts_with("RA4=") || f.starts_with("RA6="))
}

/// Every rule, as text.
fn rules() -> Vec<String> {
    let mut found = Vec::new();
    unsafe {
        let path: Vec<u16> = RULES.encode_utf16().chain(Some(0)).collect();
        let mut key = null_mut();
        if RegOpenKeyExW(HKEY_LOCAL_MACHINE, path.as_ptr(), 0, KEY_READ, &mut key) != 0 {
            return found;
        }
        let (mut name, mut data) = ([0u16; 512], vec![0u16; 16 * 1024]);
        for i in 0.. {
            let (mut n, mut bytes, mut kind) = (name.len() as u32, data.len() as u32 * 2, 0);
            match RegEnumValueW(key, i, name.as_mut_ptr(), &mut n, null_mut(), &mut kind, data.as_mut_ptr().cast(), &mut bytes) {
                0 if kind == REG_SZ => found.push(String::from_utf16_lossy(&data[..bytes as usize / 2]).trim_end_matches('\0').to_string()),
                0 | 234 => {} // ERROR_MORE_DATA: longer than any rule of ours
                _ => break,
            }
        }
        RegCloseKey(key);
    }
    found
}

/// The kinds of the networks this PC is on now, where the firewall is on.
fn networks() -> Vec<&'static str> {
    unsafe {
        let com = CoInitializeEx(None, COINIT_MULTITHREADED).is_ok(); // (else: it has COM of another kind)
        let found = CoCreateInstance::<_, INetFwPolicy2>(&NetFwPolicy2, None, CLSCTX_INPROC_SERVER).and_then(|p| {
            let now = p.CurrentProfileTypes()?;
            Ok(KINDS.iter().filter(|(bit, _)| now & bit != 0 && p.get_FirewallEnabled(NET_FW_PROFILE_TYPE2(*bit)).is_ok_and(|on| on.as_bool())).map(|(_, name)| *name).collect())
        });
        if com {
            CoUninitialize();
        }
        found.unwrap_or_default()
    }
}

/// The kind of network ("Private", "Public", "Domain") on which one of these ports of this app is blocked.
pub fn blocked(ports: &[u16]) -> Option<&'static str> {
    if ports.is_empty() {
        return None;
    }
    let exe = std::env::current_exe().ok()?;
    let exe = exe.to_string_lossy();
    let rules: Vec<String> = rules().into_iter().filter(|r| r.contains("Action=Block")).collect();
    networks().into_iter().find(|kind| ports.iter().any(|p| rules.iter().any(|r| blocks(r, exe.trim_start_matches(r"\\?\"), *p, kind))))
}

/// Windows' list of the apps allowed through the firewall.
pub fn open_settings() {
    if let Err(e) = std::process::Command::new("control.exe").args(["/name", "Microsoft.WindowsFirewall", "/page", "pageConfigureApps"]).spawn() {
        crate::log!("firewall settings: {e}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// As Windows 11 wrote it when it asked about the app, whether or not anyone answered.
    const ASKED: &str = r"v2.10|Action=Block|Active=TRUE|Dir=In|Protocol=6|Profile=Public|App=C:\Users\me\Downloads\itda.exe|Name=Itda|Desc=Itda|";
    const EXE: &str = r"C:\Users\Me\Downloads\Itda.exe";

    #[test]
    fn only_a_rule_that_blocks_this_app_here_counts() {
        assert!(blocks(ASKED, EXE, 8780, "Public"));
        assert!(!blocks(ASKED, EXE, 8780, "Private"), "another kind of network");
        assert!(!blocks(ASKED, r"C:\Apps\itda.exe", 8780, "Public"), "another copy");
        assert!(!blocks(&ASKED.replace("Block", "Allow"), EXE, 8780, "Public"), "allowed");
        assert!(!blocks(&ASKED.replace("Protocol=6", "Protocol=17"), EXE, 8780, "Public"), "UDP");
        assert!(!blocks(&ASKED.replace("Active=TRUE", "Active=FALSE"), EXE, 8780, "Public"), "turned off");
        assert!(!blocks(&ASKED.replace("Dir=In", "Dir=Out"), EXE, 8780, "Public"));
        assert!(blocks(&ASKED.replace("Protocol=6|Profile=Public|", ""), EXE, 8780, "Private"), "for everything");
        let some = ASKED.replace("Protocol=6|", "Protocol=6|LPort=5900|LPort=8000-8100|");
        assert_eq!([5900, 8050, 8780].map(|p| blocks(&some, EXE, p, "Public")), [true, true, false]);
        assert!(!blocks(&ASKED.replace("App=", "RA4=192.0.2.7|App="), EXE, 8780, "Public"), "for one device");
    }

    #[test]
    fn this_pc_has_rules_and_networks() {
        let t = std::time::Instant::now();
        let (rules, networks) = (rules(), networks());
        eprintln!("{} rules, on {networks:?}, {:?}", rules.len(), t.elapsed());
        assert!(rules.iter().any(|r| r.contains("Action=Allow|")), "none read");
        assert_eq!(blocked(&[]), None);
    }
}
