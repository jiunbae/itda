//! Clipboard over RFB: classic CutText (Latin-1) and the Extended Clipboard
//! pseudo-encoding (UTF-8, zlib) when the server announces it.

use crate::net::{sh, Shared, WM_CLIP};
use flate2::{read::ZlibDecoder, write::ZlibEncoder, Compression};
use std::io::{Read, Write};
use std::sync::atomic::Ordering::Relaxed;


const TEXT: u32 = 1;
const CAPS: u32 = 1 << 24;
const REQUEST: u32 = 1 << 25;
const PEEK: u32 = 1 << 26;
const NOTIFY: u32 = 1 << 27;
const PROVIDE: u32 = 1 << 28;
const MAX_TEXT: u32 = 16 << 20;

/// Clipboard text belongs to one uninterrupted period of clipboard sharing.
#[derive(Default)]
pub struct Clipboard {
    enabled: bool,
    generation: u64,
    incoming: Option<String>,
    outgoing: Option<String>,
}

impl Clipboard {
    pub fn set_enabled(&mut self, enabled: bool) -> Option<u64> {
        if self.enabled != enabled {
            self.enabled = enabled;
            self.generation = self.generation.wrapping_add(1);
            self.incoming = None;
            self.outgoing = None;
        }
        self.generation()
    }

    pub fn generation(&self) -> Option<u64> {
        self.enabled.then_some(self.generation)
    }

    pub fn take_incoming(&mut self) -> Option<String> {
        self.incoming.take()
    }

    fn receive(&mut self, generation: u64, text: String) -> bool {
        if self.generation() != Some(generation) {
            return false;
        }
        self.incoming = Some(text);
        true
    }

    fn offer(&mut self, text: String) -> Option<u64> {
        let generation = self.generation()?;
        self.outgoing = Some(text);
        Some(generation)
    }
}

fn ext_msg(flags: u32, data: &[u8]) -> Vec<u8> {
    let mut m = vec![6, 0, 0, 0];
    m.extend_from_slice(&(-(4 + data.len() as i32)).to_be_bytes());
    m.extend_from_slice(&flags.to_be_bytes());
    m.extend_from_slice(data);
    m
}

fn provide(t: &str) -> Vec<u8> {
    let mut inner = ((t.len() + 1) as u32).to_be_bytes().to_vec();
    inner.extend_from_slice(t.as_bytes());
    inner.push(0);
    let mut z = ZlibEncoder::new(Vec::new(), Compression::fast());
    let _ = z.write_all(&inner);
    ext_msg(PROVIDE | TEXT, &z.finish().unwrap_or_default())
}

/// The most text a server takes without having asked, from its capabilities (the flags, then a
/// size for each format; text is the first one).
fn unasked(flags: u32, sizes: &[u8]) -> u32 {
    if flags & TEXT == 0 || flags & PROVIDE == 0 {
        return 0;
    }
    sizes.first_chunk().map_or(0, |b| u32::from_be_bytes(*b))
}

/// UI side: the local clipboard changed (text uses \n line endings on the wire). `pasting`: a
/// key that pastes it goes out next, so send the text itself if the server takes that, not only
/// word of it, which the server answers a round trip later.
pub fn send_local(text: &str, pasting: bool) {
    let s = sh();
    let t = text.replace("\r\n", "\n");
    let Some(generation) = s.clipboard.lock().unwrap().offer(t.clone()) else { return };
    let extended = s.ext_clip.load(Relaxed);
    if pasting && extended && t.len() < s.clip_unasked.load(Relaxed) as usize {
        s.send_clipboard(generation, &provide(&t));
    } else if let Some(m) = offer_message(t, extended, crate::rfb::APPLE.load(Relaxed)) {
        s.send_clipboard(generation, &m);
    }
}

/// What tells the server about copied text, if anything can.
fn offer_message(t: String, extended: bool, apple: bool) -> Option<Vec<u8>> {
    if extended {
        return Some(ext_msg(NOTIFY | TEXT, &[]));
    }
    // macOS Screen Sharing keeps CutText in a form nothing pastes, in place of what was copied
    // there. Its clipboard goes over SSH (see clip_ssh) or not at all.
    if apple {
        return None;
    }
    // Classic CutText is Latin-1; for anything beyond it UTF-8 is the best guess.
    let bytes: Vec<u8> = if t.chars().all(|c| (c as u32) < 0x100) { t.chars().map(|c| c as u8).collect() } else { t.into_bytes() };
    let mut m = vec![6, 0, 0, 0];
    m.extend_from_slice(&(bytes.len() as u32).to_be_bytes());
    m.extend_from_slice(&bytes);
    Some(m)
}

/// Text copied on the Mac, brought over SSH (see clip_ssh).
pub fn from_bridge(generation: u64, text: String) {
    deliver(sh(), generation, text);
}

fn deliver(s: &Shared, generation: u64, text: String) {
    let accepted = s.clipboard.lock().unwrap().receive(generation, text);
    if accepted {
        s.post(WM_CLIP);
    }
}

/// Classic ServerCutText payload.
pub fn on_classic(s: &Shared, generation: Option<u64>, bytes: Vec<u8>) {
    let Some(generation) = generation else { return };
    crate::log!("ServerCutText (classic) {} bytes", bytes.len());
    let text = String::from_utf8(bytes).unwrap_or_else(|e| e.into_bytes().iter().map(|&b| b as char).collect());
    deliver(s, generation, text);
}

/// Extended clipboard message (ServerCutText with negative length).
pub fn on_extended(s: &Shared, generation: Option<u64>, p: &[u8]) {
    if p.len() < 4 {
        return;
    }
    let flags = u32::from_be_bytes([p[0], p[1], p[2], p[3]]);
    let data = &p[4..];
    if flags & CAPS != 0 {
        crate::log!("extended clipboard supported (server caps {flags:#010x})");
        s.ext_clip.store(true, Relaxed);
        s.clip_unasked.store(unasked(flags, data), Relaxed);
        s.send(&ext_msg(CAPS | TEXT | REQUEST | PEEK | NOTIFY | PROVIDE, &MAX_TEXT.to_be_bytes()));
        return;
    }
    let Some(generation) = generation else { return };
    let (outgoing, formats) = {
        let clipboard = s.clipboard.lock().unwrap();
        if clipboard.generation() != Some(generation) {
            return;
        }
        let outgoing = if flags & REQUEST != 0 && flags & TEXT != 0 {
            clipboard.outgoing.clone()
        } else {
            None
        };
        let formats = if clipboard.outgoing.is_some() { TEXT } else { 0 };
        (outgoing, formats)
    };
    if flags & REQUEST != 0 && flags & TEXT != 0 {
        let Some(t) = outgoing else { return };
        s.send_clipboard(generation, &provide(&t));
    } else if flags & PEEK != 0 {
        s.send_clipboard(generation, &ext_msg(NOTIFY | formats, &[]));
    } else if flags & NOTIFY != 0 {
        if flags & TEXT != 0 {
            s.send_clipboard(generation, &ext_msg(REQUEST | TEXT, &[])); // server has new text: fetch it
        }
    } else if flags & PROVIDE != 0 && flags & TEXT != 0 {
        let mut inner = Vec::new();
        // (At most 16 MB of text: a small compressed message must not expand without end.)
        let _ = ZlibDecoder::new(data).take(16 << 20).read_to_end(&mut inner);
        if inner.len() < 4 {
            return;
        }
        let n = u32::from_be_bytes([inner[0], inner[1], inner[2], inner[3]]) as usize;
        let body = &inner[4..(4 + n).min(inner.len())];
        let body = body.strip_suffix(&[0]).unwrap_or(body);
        crate::log!("clipboard from server: {} bytes (UTF-8)", body.len());
        deliver(s, generation, String::from_utf8_lossy(body).into_owned());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_macs_own_clipboard_survives_a_copy_here() {
        let offer = |extended, apple| offer_message("hi".into(), extended, apple);
        assert_eq!(offer(false, false).as_deref(), Some(&b"\x06\0\0\0\0\0\0\x02hi"[..]));
        assert!(offer(true, false).is_some());
        assert_eq!(offer(false, true), None, "macOS Screen Sharing would empty its clipboard");
    }

    #[test]
    fn text_sent_unasked_only_as_the_server_takes_it() {
        let all = CAPS | TEXT | REQUEST | PEEK | NOTIFY | PROVIDE;
        assert_eq!(unasked(all, &MAX_TEXT.to_be_bytes()), MAX_TEXT);
        assert_eq!(unasked(all & !PROVIDE, &MAX_TEXT.to_be_bytes()), 0);
        assert_eq!(unasked(all & !TEXT, &MAX_TEXT.to_be_bytes()), 0);
        assert_eq!(unasked(all, &[]), 0);
        // What it gets is what a share reads.
        let m = provide("새 글");
        assert_eq!(m[8..12], (PROVIDE | TEXT).to_be_bytes());
        assert_eq!(crate::rfb::clip_text(&m[12..]).as_deref(), Some("새 글"));
    }

    #[test]
    fn clipboard_revocation_clears_both_transfers_and_rejects_old_deliveries() {
        let mut clipboard = Clipboard::default();
        assert!(clipboard.offer("disabled copy".into()).is_none());

        let first = clipboard.set_enabled(true).unwrap();
        assert_eq!(clipboard.offer("old local copy".into()), Some(first));
        assert!(clipboard.receive(first, "old remote copy".into()));
        clipboard.set_enabled(false);
        assert!(clipboard.outgoing.is_none());
        assert!(clipboard.take_incoming().is_none());
        assert!(!clipboard.receive(first, "late copy while disabled".into()));

        let current = clipboard.set_enabled(true).unwrap();
        assert_ne!(current, first);
        assert!(clipboard.outgoing.is_none());
        assert!(!clipboard.receive(first, "late copy after re-enable".into()));
        assert!(clipboard.receive(current, "current remote copy".into()));
        assert_eq!(clipboard.take_incoming().as_deref(), Some("current remote copy"));
        assert_eq!(clipboard.offer("current local copy".into()), Some(current));
        assert_eq!(clipboard.set_enabled(true), Some(current));
        assert_eq!(clipboard.outgoing.as_deref(), Some("current local copy"));
    }
}
