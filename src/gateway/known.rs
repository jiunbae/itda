//! A signed cookie identifies a browser that has already entered the current PIN.
//! It grants an independent PIN rate limit, never an authenticated session.
use ring::hmac;

pub(super) const COOKIE: &str = "itda_known_device";
const TTL: u64 = 30 * 24 * 3600;
pub(super) type Id = [u8; 16];

pub(super) struct Devices(hmac::Key);

impl Devices {
    pub(super) fn new(secret: &[u8]) -> Self {
        Self(hmac::Key::new(hmac::HMAC_SHA256, secret))
    }

    fn message(value: &str, secure: bool) -> String {
        format!(
            "itda-known-device-v1|{}|{value}",
            if secure { "https" } else { "http" }
        )
    }

    pub(super) fn validate(&self, cookie: &str, now: u64, secure: bool) -> Option<Id> {
        let (value, mac) = cookie.rsplit_once('.')?;
        let (id, expires) = value.split_once('.')?;
        let id = decode_hex(id)?;
        let expires: u64 = expires.parse().ok()?;
        if expires <= now || expires - now > TTL {
            return None;
        }
        hmac::verify(
            &self.0,
            Self::message(value, secure).as_bytes(),
            &decode_hex::<32>(mac)?,
        )
        .ok()?;
        Some(id)
    }

    fn seal(&self, id: Id, now: u64, secure: bool) -> String {
        let value = format!("{}.{}", hex(&id), now + TTL);
        let mac = hmac::sign(&self.0, Self::message(&value, secure).as_bytes());
        format!("{value}.{}", hex(mac.as_ref()))
    }

    /// The browser's id (kept, or new) and its Set-Cookie line.
    pub(super) fn cookie(&self, id: Option<Id>, now: u64, secure: bool) -> Option<(Id, String)> {
        let id = match id {
            Some(id) => id,
            None => {
                let mut id = [0u8; 16];
                getrandom::getrandom(&mut id).ok()?;
                id
            }
        };
        let token = self.seal(id, now, secure);
        let secure_attr = if secure { "; Secure" } else { "" };
        Some((id, format!("Set-Cookie: {COOKIE}={token}; Path=/; HttpOnly; SameSite=Strict; Max-Age={TTL}{secure_attr}\r\n")))
    }
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn decode_hex<const N: usize>(text: &str) -> Option<[u8; N]> {
    if text.len() != 2 * N || !text.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let mut bytes = [0; N];
    for (i, byte) in bytes.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&text[i * 2..i * 2 + 2], 16).ok()?;
    }
    Some(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cookie_is_bound_to_key_transport_expiry_and_device() {
        let devices = Devices::new(&[42; 32]);
        let id = [17; 16];
        let now = 123;
        let token = devices.seal(id, now, true);
        assert_eq!(devices.validate(&token, now, true), Some(id));
        assert_eq!(devices.validate(&token, now, false), None);
        assert_eq!(Devices::new(&[43; 32]).validate(&token, now, true), None);
        assert_eq!(devices.validate(&token, now + TTL, true), None);
        let changed = format!("0{}", &token[1..]);
        assert_eq!(devices.validate(&changed, now, true), None);
        let (renewed_id, renewed) = devices.cookie(Some(id), now + 1, true).unwrap();
        assert_eq!(renewed_id, id);
        assert!(renewed.ends_with("; Secure\r\n"));
        let token = renewed
            .strip_prefix(&format!("Set-Cookie: {COOKIE}="))
            .unwrap()
            .split(';')
            .next()
            .unwrap();
        assert_eq!(devices.validate(token, now + 1, true), Some(id));
    }
}
