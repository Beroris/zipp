//! The 8-digit code two people compare before one of them marks the other's device as their own.
//!
//! Someone in the middle has a TLS session with each side, so the two sides' codes come from
//! different sessions. That isn't enough on its own with so few codes: one made from the
//! session alone can be worked out as soon as the handshake is done, so they could keep
//! connecting until both codes happened to match, in seconds and with nobody seeing it. So each
//! side adds a random number, and the order they're told in leaves one guess:
//!
//! ```text
//! sender                                  receiver
//!                        ◀───────────   Seal (a hash of its number: fixed, but not told)
//!   Nonce (its number)   ───────────▶
//!                                         (the request goes up on the receiver's screen)
//!                        ◀───────────   Reveal (its number; the sender checks it against the seal)
//! ```
//!
//! The receiver's number is fixed before it learns the sender's, and the sender's is told before
//! it learns the receiver's, so neither can be picked to make a code come out. Whoever is in the
//! middle plays both parts and is held to both. Each guess takes another request on the
//! receiver's screen, another send, or one of a send's five reconnects, and one in a hundred million is right.
//!
//! It has eight digits because the codes of versions up to 1.1 have six, and come from the session
//! alone. Each device only knows the version of whoever it's talking to, so with one old device
//! and one new, someone in the middle can speak each one's version and hide that; they could then
//! make the old one's code anything they like, even the first six digits of the new one's, so
//! whoever compares is told there are eight. Nor can they put a code in their device's name
//! ([`crate::proto::name_without_a_code`]), except for a version up to 1.1 to show.

use crate::identity::DeviceId;
use ring::digest;

pub type Nonce = [u8; 32];

/// What both codes are tied to: this TLS session and the devices at its ends.
#[derive(Clone)]
pub struct Session {
    /// From the TLS exporter, so both ends have it and nobody else does.
    pub channel: [u8; 32],
    pub sender: DeviceId,
    pub receiver: DeviceId,
}

impl Session {
    /// What the receiver says of its number before it's told the sender's.
    pub fn seal(&self, receiver: &Nonce) -> [u8; 32] {
        self.hash(b"zipp/2 seal", &[receiver])
    }

    /// "4829 1307"
    pub fn code(&self, sender: &Nonce, receiver: &Nonce) -> String {
        let h = self.hash(b"zipp/2 code", &[sender, receiver]);
        let n = u64::from_be_bytes(h[..8].try_into().expect("eight bytes")) % 100_000_000;
        format!("{:04} {:04}", n / 10_000, n % 10_000)
    }

    /// Everything hashed has a fixed length but the label, and no label starts another, so two
    /// different inputs never run together into the same bytes.
    fn hash(&self, label: &[u8], numbers: &[&Nonce]) -> [u8; 32] {
        let mut h = digest::Context::new(&digest::SHA256);
        h.update(label);
        h.update(&self.channel);
        h.update(&self.sender.0);
        h.update(&self.receiver.0);
        numbers.iter().for_each(|n| h.update(*n));
        h.finish().as_ref().try_into().expect("SHA-256 is 32 bytes")
    }
}

/// A new random number. None only if the system has no randomness to give.
pub fn nonce() -> Option<Nonce> {
    let mut n = [0u8; 32];
    ring::rand::SecureRandom::fill(&ring::rand::SystemRandom::new(), &mut n).ok()?;
    Some(n)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn session() -> Session {
        Session { channel: [1; 32], sender: DeviceId([2; 32]), receiver: DeviceId([3; 32]) }
    }

    /// Other versions have to get the same: these values can't change under "zipp/2".
    #[test]
    fn the_code_and_seal_stay_as_they_are() {
        assert_eq!(session().code(&[4; 32], &[5; 32]), "9869 2309");
        let seal: String = session().seal(&[5; 32]).iter().map(|b| format!("{b:02x}")).collect();
        assert_eq!(seal, "cdb8f869b550bd96a21a4bd051e9693346965051ad690c0a237ff87ded33cafb");
    }

    #[test]
    fn everything_in_it_changes_the_code() {
        let code = session().code(&[4; 32], &[5; 32]);
        // Never to be taken for an older version's, which is six digits.
        assert_eq!((code.len(), code.chars().filter(char::is_ascii_digit).count()), (9, 8));
        let other = |change: fn(&mut Session)| {
            let mut s = session();
            change(&mut s);
            s.code(&[4; 32], &[5; 32])
        };
        assert_ne!(other(|s| s.channel[31] ^= 1), code);
        assert_ne!(other(|s| s.sender.0[0] ^= 1), code);
        assert_ne!(other(|s| s.receiver.0[0] ^= 1), code);
        assert_ne!(other(|s| std::mem::swap(&mut s.sender, &mut s.receiver)), code);
        assert_ne!(session().code(&[6; 32], &[5; 32]), code);
        assert_ne!(session().code(&[4; 32], &[6; 32]), code);
        assert_ne!(session().code(&[5; 32], &[4; 32]), code);
        assert_ne!(session().seal(&[5; 32]), session().seal(&[6; 32]));
    }
}
