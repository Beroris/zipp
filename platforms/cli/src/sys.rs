//! Where things live and what this computer is.
//!
//! On Linux and macOS the command shares its settings folder with the desktop app, so a computer
//! is one device whichever of the two is running (only one can run at a time). On Windows it keeps
//! its own folder, apart from the Windows app's: there it's for testing.

use std::path::PathBuf;
use std::sync::OnceLock;

use zipp_core::identity::Identity;
use zipp_core::proto::DeviceKind;

static PROFILE: OnceLock<String> = OnceLock::new();

/// Same rule as the desktop app's, so both find the same folder.
pub fn set_profile(name: Option<&str>) {
    let base = if cfg!(debug_assertions) { "Dev" } else { "" };
    let clean: String = name.unwrap_or("").chars().filter(|c| c.is_ascii_alphanumeric()).take(24).collect();
    let _ = PROFILE.set(format!("{base}{clean}"));
}

fn profile() -> &'static str {
    PROFILE.get().map(String::as_str).unwrap_or("")
}

/// The `--profile` the user gave, for commands that start Zipp again (the service).
pub fn profile_arg() -> Option<String> {
    let p = profile().strip_prefix("Dev").unwrap_or(profile());
    (!p.is_empty()).then(|| p.to_owned())
}

pub fn home() -> PathBuf {
    let var = if cfg!(windows) { "USERPROFILE" } else { "HOME" };
    std::env::var_os(var).map(PathBuf::from).unwrap_or_else(std::env::temp_dir)
}

/// Settings, your own devices, history and the device key.
pub fn data_dir() -> PathBuf {
    let p = profile();
    let dir = if cfg!(windows) {
        let base = std::env::var_os("APPDATA").map(PathBuf::from).unwrap_or_else(std::env::temp_dir);
        base.join(if p.is_empty() { "Zipp CLI".to_owned() } else { format!("Zipp CLI {p}") })
    } else if cfg!(target_os = "macos") {
        home().join("Library/Application Support").join(if p.is_empty() { "Zipp".to_owned() } else { format!("Zipp {p}") })
    } else {
        let base = std::env::var_os("XDG_CONFIG_HOME").map(PathBuf::from).filter(|p| p.is_absolute()).unwrap_or_else(|| home().join(".config"));
        base.join(if p.is_empty() { "zipp".to_owned() } else { format!("zipp-{}", p.to_lowercase()) })
    };
    let _ = std::fs::create_dir_all(&dir);
    dir
}

pub fn downloads_dir() -> PathBuf {
    #[cfg(target_os = "linux")]
    if let Some(d) = output("xdg-user-dir", &["DOWNLOAD"]).map(PathBuf::from)
        && d.is_absolute()
        && d != home()
    {
        return d;
    }
    home().join("Downloads")
}

/// Runs a small command and returns what it printed, trimmed. None if it failed or printed
/// nothing.
#[cfg_attr(windows, allow(dead_code))]
pub fn output(cmd: &str, args: &[&str]) -> Option<String> {
    use std::process::{Command, Stdio};
    let out = Command::new(cmd).args(args).stdin(Stdio::null()).stderr(Stdio::null()).output().ok()?;
    let s = String::from_utf8_lossy(&out.stdout).trim().to_owned();
    (out.status.success() && !s.is_empty()).then_some(s)
}

/// The name people know this computer by: the Mac's name, the Linux pretty hostname, or the
/// host name.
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
    #[cfg(unix)]
    {
        let mut buf = [0u8; 256];
        let ok = unsafe { libc::gethostname(buf.as_mut_ptr() as *mut libc::c_char, buf.len()) } == 0;
        let len = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
        let name = if ok { String::from_utf8_lossy(&buf[..len]).trim_end_matches(".local").to_owned() } else { String::new() };
        if !name.trim().is_empty() {
            return name;
        }
    }
    #[cfg(windows)]
    if let Some(n) = std::env::var_os("COMPUTERNAME").map(|n| n.to_string_lossy().into_owned())
        && !n.trim().is_empty()
    {
        return n;
    }
    if cfg!(target_os = "macos") { "Mac".into() } else { "Linux PC".into() }
}

/// A battery means a laptop; everything else, servers included, counts as a desktop.
pub fn device_kind() -> DeviceKind {
    #[cfg(target_os = "macos")]
    let battery = output("pmset", &["-g", "batt"]).is_some_and(|s| s.contains("InternalBattery"));
    #[cfg(target_os = "linux")]
    let battery =
        std::fs::read_dir("/sys/class/power_supply").is_ok_and(|rd| rd.flatten().any(|e| std::fs::read_to_string(e.path().join("type")).is_ok_and(|t| t.trim() == "Battery")));
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    let battery = false;
    if battery { DeviceKind::Laptop } else { DeviceKind::Desktop }
}

/// Loads the device's key, or makes and saves a new one: in a file only this user can read.
#[cfg(unix)]
pub fn identity(dir: &std::path::Path) -> Result<Identity, String> {
    zipp_core::identity::load_or_create_file(dir).map(|(id, _)| id)
}

/// Windows (testing only): a plain file in the user's own AppData, which only they can read.
#[cfg(windows)]
pub fn identity(dir: &std::path::Path) -> Result<Identity, String> {
    let path = dir.join("identity.bin");
    if let Ok(blob) = std::fs::read(&path)
        && let Some(id) = Identity::from_blob(&blob)
    {
        return Ok(id);
    }
    let id = Identity::generate()?;
    std::fs::write(&path, id.to_blob()).map_err(|e| e.to_string())?;
    Ok(id)
}

/// Whether a web page sent here can be opened: on a computer with a desktop, not on a server
/// reached over SSH. `ZIPP_NO_OPEN=1` turns it off (for tests).
pub fn can_open_urls() -> bool {
    if std::env::var_os("ZIPP_NO_OPEN").is_some_and(|v| v == "1") {
        return false;
    }
    if cfg!(target_os = "linux") { std::env::var_os("DISPLAY").is_some() || std::env::var_os("WAYLAND_DISPLAY").is_some() } else { true }
}

/// Opens a web page in the default browser, when there's a desktop to open it on.
pub fn open_url(url: &str) {
    let Some(url) = zipp_core::proto::clean_link(url) else { return };
    if !can_open_urls() {
        return;
    }
    use std::process::{Command, Stdio};
    let mut c = if cfg!(windows) {
        // By its full path: by name alone, one beside this program would be run first.
        let windows = std::env::var_os("SystemRoot").unwrap_or_else(|| r"C:\Windows".into());
        let mut c = Command::new(std::path::Path::new(&windows).join(r"System32\rundll32.exe"));
        c.arg("url.dll,FileProtocolHandler");
        c
    } else if cfg!(target_os = "macos") {
        Command::new("open")
    } else {
        Command::new("xdg-open")
    };
    let _ = c.arg(&url).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).spawn();
}
