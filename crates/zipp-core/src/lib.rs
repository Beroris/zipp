//! Zipp's core. Everything here is platform-neutral: no window, tray or OS shell calls.
//! A platform crate (`platforms/windows`) supplies paths, the device name and a place to show
//! events, and drives an [`engine::Engine`].
//!
//! Layers, bottom up:
//! - [`identity`]: each device's key and self-signed certificate. The SHA-256 of that
//!   certificate is the device's ID, so an ID can't be claimed without the key.
//! - [`tls`]: TLS 1.3 configs that require a certificate from both sides and check pins.
//! - [`wire`] and [`proto`]: a length-prefixed binary protocol with hard size limits.
//! - [`names`]: turning names from the network into safe local file names.
//! - [`manifest`]: walking what the user picked into a list of entries to offer.
//! - [`transfer`]: streaming files in both directions with bounded memory.
//! - [`pairing`]: the 8-digit code two people compare to know nobody is in between.
//! - [`code`]: Zipp codes (QR codes), so a device that reads one can find this one and prove
//!   it was in the room.
//! - [`share`]: sharing files as a link a browser can open.
//! - [`discovery`]: DNS-SD over mDNS, so phones (Bonjour, Android NSD) can join later.
//! - [`store`]: settings, trusted devices and history on disk.
//! - [`report`]: the address of the form on GitHub that reports a problem.
//! - [`engine`]: ties it all together and reports [`engine::Event`]s.

pub mod base32;
pub mod code;
pub mod discovery;
pub mod engine;
pub mod fsx;
pub mod identity;
pub mod manifest;
pub mod names;
pub mod pairing;
pub mod proto;
pub mod report;
pub mod resume;
pub mod share;
pub mod store;
pub mod tls;
pub mod transfer;
pub mod wire;

/// Bumped when the wire format changes incompatibly. Peers refuse a different major version.
pub const PROTOCOL_VERSION: u16 = 1;
/// TLS ALPN identifier, so a stray TLS client (or a different protocol) fails the handshake.
/// Two devices that both know this one make a code to compare ([`pairing`]).
pub const ALPN: &[u8] = b"zipp/2";
/// What versions up to 1.1 know. Everything works with them but the code: theirs could be faked
/// by someone in the middle, so none is shown, and such a device can't be made one's own by it.
pub const ALPN_OLD: &[u8] = b"zipp/1";
/// The TCP port the receiver listens on when it's free. Discovery advertises the real port,
/// so a busy port only matters for manual connections.
pub const DEFAULT_PORT: u16 = 41820;
/// DNS-SD service type. Instance names are the device ID's short form.
pub const SERVICE_TYPE: &str = "_zipp._tcp.local.";

/// An I/O error in plain words, to finish a sentence ("Couldn't share that: {}"): what went
/// wrong, without the system's "(os error 5)". Zipp's own messages pass through as they are.
pub fn plain_error(e: &std::io::Error) -> String {
    use std::io::ErrorKind as K;
    if e.get_ref().is_some() {
        return in_sentence(&e.to_string());
    }
    let code = e.raw_os_error().unwrap_or(0);
    if cfg!(windows) {
        match code {
            // ERROR_SHARING_VIOLATION and ERROR_LOCK_VIOLATION.
            32 | 33 => return "another app is using it".into(),
            // ERROR_DISK_FULL and ERROR_HANDLE_DISK_FULL.
            112 | 39 => return "the disk is full".into(),
            // WSAENETUNREACH, WSAEHOSTUNREACH, WSAEHOSTDOWN.
            10051 | 10065 | 10064 => return "it isn't on this network now".into(),
            // WSAETIMEDOUT.
            10060 => return "it didn't answer".into(),
            _ => {}
        }
    }
    match e.kind() {
        K::NotFound => "it isn't there any more".into(),
        K::PermissionDenied => "access to it was refused".into(),
        K::StorageFull | K::QuotaExceeded => "the disk is full".into(),
        K::ReadOnlyFilesystem => "the disk can only be read".into(),
        K::AlreadyExists => "something with that name is already there".into(),
        K::ResourceBusy => "another app is using it".into(),
        K::NetworkUnreachable | K::HostUnreachable => "it isn't on this network now".into(),
        K::NetworkDown => "this device isn't on a network".into(),
        K::TimedOut => "it didn't answer".into(),
        K::ConnectionRefused => "nothing on it is listening for Zipp".into(),
        K::ConnectionReset | K::ConnectionAborted | K::BrokenPipe | K::UnexpectedEof => "the connection was lost".into(),
        K::AddrInUse => "another app is using the port".into(),
        K::AddrNotAvailable => "that address isn't this device's".into(),
        // The system's own words, as part of a sentence: no code, no full stop.
        _ => in_sentence(e.to_string().split(" (os error").next().unwrap_or_default()),
    }
}

/// A message made to stand alone, fitted to finish a sentence: no full stop, and a lower-case
/// first letter unless it starts a name ("Zipp", "Wi-Fi") or a short form ("USB").
fn in_sentence(text: &str) -> String {
    let text = text.trim().trim_end_matches('.');
    let first = text.split_whitespace().next().unwrap_or_default();
    let keep = first == "Zipp" || first.contains('-') || first.chars().skip(1).any(|c| c.is_uppercase());
    let mut c = text.chars();
    match c.next() {
        None => "something went wrong".into(),
        Some(f) if keep => f.to_string() + c.as_str(),
        Some(f) => f.to_lowercase().chain(c).collect(),
    }
}

#[cfg(test)]
mod plain_error_tests {
    use super::plain_error;
    use std::io::{Error, ErrorKind};

    #[test]
    fn words_not_codes() {
        assert_eq!(plain_error(&Error::from(ErrorKind::NotFound)), "it isn't there any more");
        assert_eq!(plain_error(&Error::other("There are no files in what you picked.")), "there are no files in what you picked");
        assert_eq!(plain_error(&Error::other("Zipp is closing")), "Zipp is closing");
        let denied = if cfg!(windows) { 5 } else { 13 };
        assert_eq!(plain_error(&Error::from_raw_os_error(denied)), "access to it was refused");
        if cfg!(windows) {
            assert_eq!(plain_error(&Error::from_raw_os_error(32)), "another app is using it");
            assert!(!plain_error(&Error::from_raw_os_error(1117)).contains("os error"));
        }
    }
}
