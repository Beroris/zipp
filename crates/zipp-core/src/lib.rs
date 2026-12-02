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
//! - [`code`]: Zipp codes (QR codes), so a device that reads one can find this one and prove
//!   it was in the room.
//! - [`share`]: sharing files as a link a browser can open.
//! - [`discovery`]: DNS-SD over mDNS, so phones (Bonjour, Android NSD) can join later.
//! - [`store`]: settings, trusted devices and history on disk.
//! - [`engine`]: ties it all together and reports [`engine::Event`]s.

pub mod base32;
pub mod code;
pub mod discovery;
pub mod engine;
pub mod fsx;
pub mod identity;
pub mod manifest;
pub mod names;
pub mod proto;
pub mod resume;
pub mod share;
pub mod store;
pub mod tls;
pub mod transfer;
pub mod wire;

/// Bumped when the wire format changes incompatibly. Peers refuse a different major version.
pub const PROTOCOL_VERSION: u16 = 1;
/// TLS ALPN identifier, so a stray TLS client (or a different protocol) fails the handshake.
pub const ALPN: &[u8] = b"zipp/1";
/// The TCP port the receiver listens on when it's free. Discovery advertises the real port,
/// so a busy port only matters for manual connections.
pub const DEFAULT_PORT: u16 = 41820;
/// DNS-SD service type. Instance names are the device ID's short form.
pub const SERVICE_TYPE: &str = "_zipp._tcp.local.";
