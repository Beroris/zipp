//! A device's identity: one ECDSA P-256 key and a self-signed certificate made from it once.
//!
//! The device ID is the SHA-256 of the certificate's DER bytes, the same scheme Syncthing uses.
//! TLS 1.3 makes each side sign the handshake with its certificate's key, so a peer that shows
//! an ID has proven it holds that key. Names can be copied; IDs can't.
//!
//! The certificate never expires (validity runs to 9999) because nothing checks dates: trust
//! comes from pinning the ID, not from a CA.

use crate::base32;
use std::fmt;

#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct DeviceId(pub [u8; 32]);

impl DeviceId {
    pub fn of_certificate(der: &[u8]) -> DeviceId {
        let d = ring::digest::digest(&ring::digest::SHA256, der);
        let mut id = [0u8; 32];
        id.copy_from_slice(d.as_ref());
        DeviceId(id)
    }

    /// All 256 bits in base32: 52 characters. Used on the wire and on disk.
    pub fn to_text(&self) -> String {
        base32::encode(&self.0)
    }

    pub fn parse(text: &str) -> Option<DeviceId> {
        let bytes = base32::decode(text)?;
        let id: [u8; 32] = bytes.try_into().ok()?;
        Some(DeviceId(id))
    }

    /// First 40 bits as "ABCD-EFGH": short enough to show, long enough that two of the user's
    /// own devices won't collide. Never used to decide trust; only the full ID does that.
    pub fn short(&self) -> String {
        let t = base32::encode(&self.0[..5]);
        format!("{}-{}", &t[..4], &t[4..8])
    }

    /// DNS-SD instance label: 16 base32 characters (80 bits), unique on any real network.
    pub fn instance_label(&self) -> String {
        base32::encode(&self.0[..10]).to_ascii_lowercase()
    }
}

impl fmt::Debug for DeviceId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "DeviceId({})", self.short())
    }
}

impl fmt::Display for DeviceId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.short())
    }
}

impl serde::Serialize for DeviceId {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&self.to_text())
    }
}

impl<'de> serde::Deserialize<'de> for DeviceId {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let s = String::deserialize(d)?;
        DeviceId::parse(&s).ok_or_else(|| serde::de::Error::custom("bad device id"))
    }
}

/// The key and certificate, as DER. The key is PKCS#8.
#[derive(Clone)]
pub struct Identity {
    pub cert_der: Vec<u8>,
    pub key_der: Vec<u8>,
    pub id: DeviceId,
}

impl fmt::Debug for Identity {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Identity").field("id", &self.id).finish_non_exhaustive()
    }
}

impl Identity {
    pub fn generate() -> Result<Identity, String> {
        let key = rcgen::KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256).map_err(|e| e.to_string())?;
        // No subject alternative names: peers are found by ID, never by host name.
        let mut params = rcgen::CertificateParams::new(Vec::<String>::new()).map_err(|e| e.to_string())?;
        params.not_before = rcgen::date_time_ymd(2000, 1, 1);
        params.not_after = rcgen::date_time_ymd(9999, 12, 31);
        let mut dn = rcgen::DistinguishedName::new();
        dn.push(rcgen::DnType::CommonName, "Zipp device");
        params.distinguished_name = dn;
        let cert = params.self_signed(&key).map_err(|e| e.to_string())?;
        let cert_der = cert.der().to_vec();
        Ok(Identity { id: DeviceId::of_certificate(&cert_der), cert_der, key_der: key.serialize_der() })
    }

    pub fn from_parts(cert_der: Vec<u8>, key_der: Vec<u8>) -> Identity {
        Identity { id: DeviceId::of_certificate(&cert_der), cert_der, key_der }
    }

    /// One blob for storage: u32 cert length, cert, key. The platform encrypts it at rest.
    pub fn to_blob(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(4 + self.cert_der.len() + self.key_der.len());
        out.extend_from_slice(&(self.cert_der.len() as u32).to_le_bytes());
        out.extend_from_slice(&self.cert_der);
        out.extend_from_slice(&self.key_der);
        out
    }

    pub fn from_blob(blob: &[u8]) -> Option<Identity> {
        let n = u32::from_le_bytes(blob.get(..4)?.try_into().ok()?) as usize;
        let cert = blob.get(4..4usize.checked_add(n)?)?.to_vec();
        let key = blob.get(4 + n..)?.to_vec();
        if cert.is_empty() || key.is_empty() {
            return None;
        }
        Some(Identity::from_parts(cert, key))
    }
}

/// Loads the device's identity from `identity.bin` in `dir`, or makes and saves a new one. The
/// bool says whether it's new. For macOS, Linux and iOS, where the key lives in a file only this
/// user can read (mode 0600); on iOS the app's sandbox and the system's file encryption cover
/// it too. Windows encrypts it with DPAPI instead.
#[cfg(unix)]
pub fn load_or_create_file(dir: &std::path::Path) -> Result<(Identity, bool), String> {
    use std::os::unix::fs::OpenOptionsExt;
    let path = dir.join("identity.bin");
    match std::fs::read(&path) {
        Ok(blob) => {
            if let Some(id) = Identity::from_blob(&blob) {
                return Ok((id, false));
            }
            // Damaged: set it aside rather than overwrite it, and become a new device.
            let _ = std::fs::rename(&path, path.with_extension("unreadable"));
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        // Never replace the key over a read that merely failed: that would undo every pairing.
        Err(e) => return Err(format!("Couldn't read the device key ({e})")),
    }
    let id = Identity::generate()?;
    let tmp = path.with_extension("tmp");
    let written = (|| {
        use std::io::Write;
        let _ = std::fs::remove_file(&tmp);
        let mut f = std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&tmp)?;
        f.write_all(&id.to_blob())?;
        f.sync_all()?;
        drop(f);
        std::fs::rename(&tmp, &path)
    })();
    written.map_err(|e| e.to_string())?;
    Ok((id, true))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids_are_stable_and_distinct() {
        let a = Identity::generate().unwrap();
        let b = Identity::generate().unwrap();
        assert_ne!(a.id, b.id);
        let back = Identity::from_blob(&a.to_blob()).unwrap();
        assert_eq!(back.id, a.id);
        assert_eq!(DeviceId::parse(&a.id.to_text()), Some(a.id));
        assert_eq!(a.id.short().len(), 9);
        assert_eq!(a.id.instance_label().len(), 16);
    }

    #[test]
    fn bad_blobs_are_refused() {
        assert!(Identity::from_blob(&[]).is_none());
        assert!(Identity::from_blob(&[255, 255, 255, 255, 1]).is_none());
        assert!(Identity::from_blob(&[1, 0, 0, 0, 7]).is_none());
    }

    #[cfg(unix)]
    #[test]
    fn the_key_file_survives_a_restart_and_is_private() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("zipp-keyfile-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let (a, new_a) = load_or_create_file(&dir).unwrap();
        let (b, new_b) = load_or_create_file(&dir).unwrap();
        assert!(new_a && !new_b && a.id == b.id);
        let mode = std::fs::metadata(dir.join("identity.bin")).unwrap().permissions().mode();
        assert_eq!(mode & 0o077, 0, "nobody else can read it");
        std::fs::write(dir.join("identity.bin"), b"junk").unwrap();
        let (c, new_c) = load_or_create_file(&dir).unwrap();
        assert!(new_c && c.id != a.id);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
