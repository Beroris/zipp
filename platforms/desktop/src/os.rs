//! Where things live and what this computer is, on macOS and Linux.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::OnceLock;

use zipp_core::identity::Identity;
use zipp_core::proto::DeviceKind;

pub const APP_NAME: &str = "Zipp";

static PROFILE: OnceLock<String> = OnceLock::new();

pub fn set_profile(name: Option<&str>) {
    let base = if cfg!(debug_assertions) { "Dev" } else { "" };
    let clean: String = name.unwrap_or("").chars().filter(|c| c.is_ascii_alphanumeric()).take(24).collect();
    let _ = PROFILE.set(format!("{base}{clean}"));
}

fn profile() -> &'static str {
    PROFILE.get().map(String::as_str).unwrap_or("")
}

pub fn home() -> PathBuf {
    std::env::var_os("HOME").map(PathBuf::from).unwrap_or_else(std::env::temp_dir)
}

/// Settings, pairings, history and the device key. macOS: `~/Library/Application Support/Zipp`.
/// Linux: `~/.config/zipp` (or under `$XDG_CONFIG_HOME`).
pub fn data_dir() -> PathBuf {
    let p = profile();
    let dir = if cfg!(target_os = "macos") {
        let name = if p.is_empty() { APP_NAME.to_owned() } else { format!("{APP_NAME} {p}") };
        home().join("Library/Application Support").join(name)
    } else {
        let base = std::env::var_os("XDG_CONFIG_HOME").map(PathBuf::from).filter(|p| p.is_absolute()).unwrap_or_else(|| home().join(".config"));
        let name = if p.is_empty() { "zipp".to_owned() } else { format!("zipp-{}", p.to_lowercase()) };
        base.join(name)
    };
    let _ = std::fs::create_dir_all(&dir);
    dir
}

pub fn downloads_dir() -> PathBuf {
    if cfg!(target_os = "linux")
        && let Some(d) = output("xdg-user-dir", &["DOWNLOAD"]).map(PathBuf::from)
        && d.is_absolute()
        && d != home()
    {
        return d;
    }
    home().join("Downloads")
}

/// Runs a small command and returns what it printed, trimmed. None if it failed or printed
/// nothing.
pub fn output(cmd: &str, args: &[&str]) -> Option<String> {
    let out = Command::new(cmd).args(args).stdin(Stdio::null()).stderr(Stdio::null()).output().ok()?;
    let s = String::from_utf8_lossy(&out.stdout).trim().to_owned();
    (out.status.success() && !s.is_empty()).then_some(s)
}

/// Starts a command and leaves it running.
pub fn spawn(cmd: &str, args: &[&std::ffi::OsStr]) -> bool {
    Command::new(cmd).args(args).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).spawn().is_ok()
}

/// The name people know this computer by: "Alex's MacBook Pro", or the Linux pretty hostname.
pub fn computer_name() -> String {
    #[cfg(target_os = "macos")]
    if let Some(n) = output("scutil", &["--get", "ComputerName"]) {
        return n;
    }
    #[cfg(target_os = "linux")]
    if let Ok(info) = std::fs::read_to_string("/etc/machine-info")
        && let Some(n) = info.lines().find_map(|l| l.strip_prefix("PRETTY_HOSTNAME="))
    {
        let n = n.trim().trim_matches('"').trim();
        if !n.is_empty() {
            return n.to_owned();
        }
    }
    let mut buf = [0u8; 256];
    let ok = unsafe { libc::gethostname(buf.as_mut_ptr() as *mut libc::c_char, buf.len()) } == 0;
    let len = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
    let name = if ok { String::from_utf8_lossy(&buf[..len]).trim_end_matches(".local").to_owned() } else { String::new() };
    if !name.trim().is_empty() {
        name
    } else if cfg!(target_os = "macos") {
        "Mac".into()
    } else {
        "Linux PC".into()
    }
}

/// A battery means a laptop; everything else counts as a desktop.
pub fn device_kind() -> DeviceKind {
    #[cfg(target_os = "macos")]
    let battery = output("pmset", &["-g", "batt"]).is_some_and(|s| s.contains("InternalBattery"));
    #[cfg(not(target_os = "macos"))]
    let battery =
        std::fs::read_dir("/sys/class/power_supply").is_ok_and(|rd| rd.flatten().any(|e| std::fs::read_to_string(e.path().join("type")).is_ok_and(|t| t.trim() == "Battery")));
    if battery { DeviceKind::Laptop } else { DeviceKind::Desktop }
}

const KEY_FILE: &str = "identity.bin";

/// Loads the device's identity, or makes and saves a new one. The bool says whether it's new.
///
/// The key is kept in a file only this user can read (mode 0600) in the settings folder.
pub fn load_or_create_identity(dir: &Path) -> Result<(Identity, bool), String> {
    use std::os::unix::fs::OpenOptionsExt;
    let path = dir.join(KEY_FILE);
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

/// A message for when the app can't start at all, before any window exists.
pub fn show_error(text: &str) {
    #[cfg(target_os = "macos")]
    {
        let script = format!("display alert \"Zipp\" message \"{}\" as critical", text.replace('\\', "\\\\").replace('"', "\\\""));
        let _ = Command::new("osascript").args(["-e", &script]).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).status();
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = Command::new("notify-send").args(["Zipp", text]).status();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_key_survives_a_restart_and_is_private() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("zipp-key-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let (a, new_a) = load_or_create_identity(&dir).unwrap();
        let (b, new_b) = load_or_create_identity(&dir).unwrap();
        assert!(new_a && !new_b && a.id == b.id);
        let mode = std::fs::metadata(dir.join(KEY_FILE)).unwrap().permissions().mode();
        assert_eq!(mode & 0o077, 0, "nobody else can read it");
        std::fs::write(dir.join(KEY_FILE), b"junk").unwrap();
        let (c, new_c) = load_or_create_identity(&dir).unwrap();
        assert!(new_c && c.id != a.id);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
