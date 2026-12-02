//! The device's identity (its certificate and private key), kept encrypted with DPAPI so only
//! this Windows account on this PC can read it. Copying the file elsewhere doesn't copy the
//! device: there it can't be decrypted, and a new identity is made.

use std::path::Path;

use windows::Win32::Foundation::{HLOCAL, LocalFree};
use windows::Win32::Security::Cryptography::{CRYPT_INTEGER_BLOB, CRYPTPROTECT_UI_FORBIDDEN, CryptProtectData, CryptUnprotectData};
use zipp_core::identity::Identity;

const FILE: &str = "identity.bin";

fn blob(data: &[u8]) -> CRYPT_INTEGER_BLOB {
    CRYPT_INTEGER_BLOB { cbData: data.len() as u32, pbData: data.as_ptr() as *mut u8 }
}

/// Copies DPAPI's output and frees it.
fn take(out: CRYPT_INTEGER_BLOB) -> Vec<u8> {
    let v = unsafe { std::slice::from_raw_parts(out.pbData, out.cbData as usize) }.to_vec();
    unsafe {
        let _ = LocalFree(Some(HLOCAL(out.pbData as *mut _)));
    }
    v
}

fn protect(data: &[u8]) -> Option<Vec<u8>> {
    let mut out = CRYPT_INTEGER_BLOB::default();
    unsafe { CryptProtectData(&blob(data), windows::core::w!("Zipp identity"), None, None, None, CRYPTPROTECT_UI_FORBIDDEN, &mut out) }.ok()?;
    Some(take(out))
}

fn unprotect(data: &[u8]) -> Option<Vec<u8>> {
    let mut out = CRYPT_INTEGER_BLOB::default();
    unsafe { CryptUnprotectData(&blob(data), None, None, None, None, CRYPTPROTECT_UI_FORBIDDEN, &mut out) }.ok()?;
    Some(take(out))
}

/// Loads the identity, or makes and saves a new one. The bool says whether it's new.
pub fn load_or_create(dir: &Path) -> Result<(Identity, bool), String> {
    let path = dir.join(FILE);
    match read_patiently(&path) {
        Ok(sealed) => {
            if let Some(plain) = unprotect(&sealed)
                && let Some(id) = Identity::from_blob(&plain)
            {
                return Ok((id, false));
            }
            // Sealed for another Windows account or PC (it was copied here), or damaged: this
            // becomes a new device. The old file is set aside rather than overwritten.
            let _ = std::fs::rename(&path, path.with_extension("unreadable"));
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        // Never replace the key over a read that merely failed: that would quietly make this a
        // new device and undo every pairing.
        Err(e) => return Err(format!("Couldn't read the device key ({e})")),
    }
    let id = Identity::generate()?;
    let sealed = protect(&id.to_blob()).ok_or("Windows couldn't encrypt the device key")?;
    let tmp = path.with_extension("tmp");
    let written = (|| {
        use std::io::Write;
        let mut f = std::fs::File::create(&tmp)?;
        f.write_all(&sealed)?;
        f.sync_all()?;
        drop(f);
        std::fs::rename(&tmp, &path)
    })();
    written.map_err(|e| e.to_string())?;
    Ok((id, true))
}

/// Reads a file, retrying for a moment if something (a virus scanner at sign-in, say) has it
/// locked.
fn read_patiently(path: &Path) -> std::io::Result<Vec<u8>> {
    let mut tries = 0;
    loop {
        match std::fs::read(path) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound && tries < 20 => {
                tries += 1;
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
            r => return r,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips_and_survives_a_restart() {
        let dir = std::env::temp_dir().join(format!("zipp-secret-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let (a, new_a) = load_or_create(&dir).unwrap();
        let (b, new_b) = load_or_create(&dir).unwrap();
        assert!(new_a && !new_b);
        assert_eq!(a.id, b.id);
        // Stored encrypted: the certificate doesn't appear in the file.
        let raw = std::fs::read(dir.join(FILE)).unwrap();
        assert!(!raw.windows(a.cert_der.len().min(32)).any(|w| w == &a.cert_der[..32]));
        // A damaged file means a fresh identity, not a failure to start.
        std::fs::write(dir.join(FILE), b"junk").unwrap();
        let (c, new_c) = load_or_create(&dir).unwrap();
        assert!(new_c && c.id != a.id);
        assert_eq!(std::fs::read(dir.join(FILE).with_extension("unreadable")).unwrap(), b"junk", "set aside, not lost");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_locked_key_is_waited_for_not_replaced() {
        use std::os::windows::fs::OpenOptionsExt;
        let dir = std::env::temp_dir().join(format!("zipp-secret-lock-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let (a, _) = load_or_create(&dir).unwrap();
        // Something holds the file with no sharing at all, briefly.
        let lock = std::fs::OpenOptions::new().read(true).share_mode(0).open(dir.join(FILE)).unwrap();
        let release = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(200));
            drop(lock);
        });
        let (b, new_b) = load_or_create(&dir).unwrap();
        release.join().unwrap();
        assert!(!new_b && b.id == a.id, "the same device after the wait");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
