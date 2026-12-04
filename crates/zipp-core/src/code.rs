//! Zipp codes: what a QR code (or a copied link) carries so another device can find this one
//! and prove it's in the room.
//!
//! ```text
//! zipp://add?d=<device ID>&s=<secret>&a=192.168.1.20:41820,10.0.0.4:41820&n=Main%20PC
//! zipp://once?…the same…
//! ```
//!
//! The device ID is what the scanner pins in the TLS handshake, so it reaches exactly the device
//! whose screen it read, whatever the network does. The secret is one-time and short-lived, and
//! only something that saw the screen has it, so the device showing the code knows who scanned
//! it. Together that's a check in both directions with no digits to compare.

use crate::base32;
use crate::identity::DeviceId;
use std::net::SocketAddr;
use std::time::{Duration, Instant};

/// Bytes of secret in a code: 80 bits, for something that lives a few minutes and is spent once.
pub const SECRET_LEN: usize = 10;
/// How long a code to add a device lasts.
pub const PAIR_LIFE: Duration = Duration::from_secs(5 * 60);
/// How long a code to receive once lasts before it's used.
pub const ONCE_LIFE: Duration = Duration::from_secs(10 * 60);
/// Wrong secrets tried before every code on show is thrown away.
const MAX_MISSES: u32 = 20;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Purpose {
    /// Scanning makes each device one of the other's own.
    Pair,
    /// Whoever scans can send one transfer, accepted without asking.
    Once,
}

impl Purpose {
    pub fn code(self) -> u8 {
        match self {
            Purpose::Pair => 1,
            Purpose::Once => 2,
        }
    }

    pub fn from_code(c: u8) -> Option<Purpose> {
        match c {
            1 => Some(Purpose::Pair),
            2 => Some(Purpose::Once),
            _ => None,
        }
    }

    fn word(self) -> &'static str {
        match self {
            Purpose::Pair => "add",
            Purpose::Once => "once",
        }
    }
}

/// A code read from a QR code or a pasted link.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Link {
    pub purpose: Purpose,
    pub id: DeviceId,
    pub secret: [u8; SECRET_LEN],
    pub addrs: Vec<SocketAddr>,
    /// The name the device gave itself. Only for showing before connecting; the handshake's
    /// own Hello gives the real one.
    pub name: String,
}

impl Link {
    pub fn to_text(&self) -> String {
        let addrs: Vec<String> = self.addrs.iter().map(|a| a.to_string()).collect();
        format!("zipp://{}?d={}&s={}&a={}&n={}", self.purpose.word(), self.id.to_text(), base32::encode(&self.secret), addrs.join(","), percent_encode(&self.name))
    }

    /// Reads a link, ignoring the case of the scheme and the space around it. None if it isn't
    /// a Zipp code.
    pub fn parse(text: &str) -> Option<Link> {
        let text = text.trim();
        let rest = text.get(..7).filter(|s| s.eq_ignore_ascii_case("zipp://")).map(|_| &text[7..])?;
        let (word, query) = rest.split_once('?')?;
        let purpose = match word.trim_end_matches('/').to_ascii_lowercase().as_str() {
            "add" => Purpose::Pair,
            "once" => Purpose::Once,
            _ => return None,
        };
        let (mut id, mut secret, mut addrs, mut name) = (None, None, Vec::new(), String::new());
        for pair in query.split('&') {
            let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
            match k {
                "d" => id = DeviceId::parse(v),
                "s" => secret = base32::decode(v).and_then(|b| <[u8; SECRET_LEN]>::try_from(b).ok()),
                "a" => addrs = v.split(',').filter_map(|a| a.parse().ok()).take(8).collect(),
                "n" => name = crate::proto::clean_device_name(&percent_decode(v)),
                _ => {}
            }
        }
        Some(Link { purpose, id: id?, secret: secret?, addrs, name })
    }
}

fn percent_encode(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || b"-._~".contains(&b) {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// The web page in a "send this page" link, `zipp://send?u=<percent-encoded address>`: what a
/// phone's share sheet hands to Zipp. None if it isn't one, or carries no usable web address.
pub fn send_link_target(text: &str) -> Option<String> {
    let text = text.trim();
    let rest = text.get(..12).filter(|s| s.eq_ignore_ascii_case("zipp://send?")).map(|_| &text[12..])?;
    let u = rest.split('&').find_map(|p| p.strip_prefix("u="))?;
    crate::proto::clean_link(&percent_decode(u))
}

fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%'
            && let Some(v) = s.get(i + 1..i + 3).and_then(|h| u8::from_str_radix(h, 16).ok())
        {
            out.push(v);
            i += 3;
            continue;
        }
        out.push(if b[i] == b'+' { b' ' } else { b[i] });
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Compares secrets in time that doesn't depend on where they differ.
pub fn same(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

/// A code this device is showing.
#[derive(Clone, Debug)]
struct Ticket {
    purpose: Purpose,
    secret: [u8; SECRET_LEN],
    expires: Instant,
    /// A receive-once code, once a device has used it: only that device may carry on with it,
    /// and only with that one transfer (reconnecting part-way), until it's done.
    bound: Option<(DeviceId, [u8; 16])>,
}

/// The codes on show, at most one of each kind.
#[derive(Debug, Default)]
pub struct Tickets {
    live: Vec<Ticket>,
    misses: u32,
    /// Pairing codes just used, and by whom: if the yes didn't get back to that device, it can ask
    /// again with the same code for a minute and hear it again.
    spent: Vec<([u8; SECRET_LEN], DeviceId, Instant)>,
}

/// How long a used pairing code still answers the device that used it.
const PAIR_REPLAY: std::time::Duration = std::time::Duration::from_secs(60);

/// What a claim on a code came to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Claimed {
    /// Good, and the first use: the code on screen can go.
    Fresh,
    /// Good, by the device already using it.
    Again,
    No,
}

impl Tickets {
    /// A new code, replacing any of the same kind still on show. Returns its secret.
    pub fn issue(&mut self, purpose: Purpose) -> ([u8; SECRET_LEN], Instant) {
        let mut secret = [0u8; SECRET_LEN];
        let _ = ring::rand::SecureRandom::fill(&ring::rand::SystemRandom::new(), &mut secret);
        let life = if purpose == Purpose::Pair { PAIR_LIFE } else { ONCE_LIFE };
        let expires = Instant::now() + life;
        self.live.retain(|t| t.purpose != purpose || t.bound.is_some());
        self.live.push(Ticket { purpose, secret, expires, bound: None });
        self.misses = 0;
        (secret, expires)
    }

    /// Takes a code off show (its dialog closed). A receive-once code already in use stays for
    /// the device using it.
    pub fn withdraw(&mut self, purpose: Purpose) {
        self.live.retain(|t| t.purpose != purpose || t.bound.is_some());
    }

    /// The device was just taken off this person's list: a pairing code it used no longer
    /// answers it, so asking again can't put it back.
    pub fn unspend(&mut self, by: DeviceId) {
        self.spent.retain(|(_, d, _)| *d != by);
    }

    /// Takes every code of a kind away, even one in use: receiving from nobody.
    pub fn forget(&mut self, purpose: Purpose) {
        self.live.retain(|t| t.purpose != purpose);
    }

    /// Checks a claim from `by`. A pairing code is spent at once; a receive-once code is bound to
    /// the first device that uses it and to what it sends with it (`transfer`, which a pairing
    /// code doesn't look at): one code, one send.
    pub fn claim(&mut self, purpose: Purpose, secret: &[u8], by: DeviceId, transfer: [u8; 16]) -> Claimed {
        let now = Instant::now();
        self.live.retain(|t| t.expires > now);
        self.spent.retain(|(_, _, until)| *until > now);
        if purpose == Purpose::Pair && self.spent.iter().any(|(s, d, _)| *d == by && same(s, secret)) {
            return Claimed::Again;
        }
        let found = self.live.iter().position(|t| t.purpose == purpose && same(&t.secret, secret));
        let Some(k) = found else {
            self.misses += 1;
            if self.misses >= MAX_MISSES {
                // Someone is guessing: nothing on show is safe to leave there.
                self.live.retain(|t| t.bound.is_some());
            }
            return Claimed::No;
        };
        let t = &mut self.live[k];
        match (purpose, t.bound) {
            (Purpose::Pair, _) => {
                let t = self.live.remove(k);
                self.spent.push((t.secret, by, now + PAIR_REPLAY));
                Claimed::Fresh
            }
            (Purpose::Once, None) => {
                t.bound = Some((by, transfer));
                // Long enough to ride out a reconnect or two.
                t.expires = now + ONCE_LIFE;
                Claimed::Fresh
            }
            (Purpose::Once, Some(bound)) if bound == (by, transfer) => {
                t.expires = now + ONCE_LIFE;
                Claimed::Again
            }
            (Purpose::Once, Some(_)) => Claimed::No,
        }
    }

    /// The transfer a receive-once code let in is done: the code is used up.
    pub fn spend(&mut self, secret: &[u8; SECRET_LEN]) {
        self.live.retain(|t| &t.secret != secret);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_send_link_carries_its_web_page() {
        let page = "https://example.com/a b?x=1&y=2#top";
        let link = format!("zipp://send?u={}", percent_encode("https://example.com/a%20b?x=1&y=2#top"));
        assert_eq!(send_link_target(&link).as_deref(), Some("https://example.com/a%20b?x=1&y=2#top"));
        assert!(send_link_target(&format!("zipp://send?u={}", percent_encode(page))).is_none(), "a space isn't a web address");
        assert!(send_link_target(&format!("ZIPP://SEND?u={}", percent_encode("http://x.org"))).is_some());
        assert!(send_link_target(&format!("zipp://send?u={}", percent_encode("file:///etc/passwd"))).is_none());
        assert!(send_link_target("zipp://add?u=https%3A%2F%2Fx.org").is_none());
        assert!(Link::parse(&format!("zipp://send?u={}", percent_encode("http://x.org"))).is_none());
    }

    fn link() -> Link {
        Link {
            purpose: Purpose::Pair,
            id: DeviceId([7; 32]),
            secret: [9; SECRET_LEN],
            addrs: vec!["192.168.1.20:41820".parse().unwrap(), "[fe80::1]:41820".parse().unwrap()],
            name: "Alex's PC & co".into(),
        }
    }

    #[test]
    fn links_round_trip() {
        let l = link();
        let text = l.to_text();
        assert!(text.starts_with("zipp://add?d="));
        assert_eq!(Link::parse(&text), Some(l.clone()));
        assert_eq!(Link::parse(&format!("  ZIPP://add?{}  ", text.split_once('?').unwrap().1)), Some(l));
        assert_eq!(Link::parse("https://example.com"), None);
        assert_eq!(Link::parse("zipp://add?d=AAAA&s=BBBB"), None);
    }

    #[test]
    fn codes_are_spent() {
        let (a, b) = (DeviceId([1; 32]), DeviceId([2; 32]));
        let mut t = Tickets::default();
        let (s, _) = t.issue(Purpose::Pair);
        let (one, two) = ([1; 16], [2; 16]);
        assert_eq!(t.claim(Purpose::Once, &s, a, one), Claimed::No);
        assert_eq!(t.claim(Purpose::Pair, &s, a, one), Claimed::Fresh);
        // The device that used it can hear the yes again; nobody else can use it.
        assert_eq!(t.claim(Purpose::Pair, &s, a, two), Claimed::Again);
        assert_eq!(t.claim(Purpose::Pair, &s, b, one), Claimed::No);
        // Taken off the list since: asking again doesn't put it back.
        t.unspend(a);
        assert_eq!(t.claim(Purpose::Pair, &s, a, one), Claimed::No);

        let (s, _) = t.issue(Purpose::Once);
        assert_eq!(t.claim(Purpose::Once, &s, a, one), Claimed::Fresh);
        // The same send, reconnecting, carries on; another send from the same device doesn't.
        assert_eq!(t.claim(Purpose::Once, &s, a, one), Claimed::Again);
        assert_eq!(t.claim(Purpose::Once, &s, a, two), Claimed::No);
        assert_eq!(t.claim(Purpose::Once, &s, b, one), Claimed::No);
        t.spend(&s);
        assert_eq!(t.claim(Purpose::Once, &s, a, one), Claimed::No);
    }
}
