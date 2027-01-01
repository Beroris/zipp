//! Small Win32 helpers: wide strings, the registry, folders, names.

use std::path::PathBuf;
use std::sync::OnceLock;

use windows::Win32::Foundation::ERROR_SUCCESS;
use windows::Win32::System::Registry::*;
use windows::Win32::UI::Shell::{KNOWN_FOLDER_FLAG, SHGetKnownFolderPath};
use windows::core::{GUID, PCWSTR};

pub const APP_NAME: &str = "Zipp";
/// The value the app's "Start when I sign in" switch and the installer both write.
pub const RUN_VALUE: &str = "Zipp";
pub const RUN_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";

/// A `--profile <name>` runs a separate copy with its own settings and identity, so two can run
/// side by side on one PC for testing. Development builds are a profile of their own, so one can
/// run beside an installed copy instead of handing over to it.
static PROFILE: OnceLock<String> = OnceLock::new();

pub fn set_profile(name: Option<&str>) {
    let base = if cfg!(debug_assertions) { "Dev" } else { "" };
    let clean: String = name.unwrap_or("").chars().filter(|c| c.is_ascii_alphanumeric()).take(24).collect();
    let _ = PROFILE.set(format!("{base}{clean}"));
}

fn profile() -> &'static str {
    PROFILE.get().map(String::as_str).unwrap_or("")
}

fn suffixed(base: &str, sep: &str) -> String {
    if profile().is_empty() { base.to_owned() } else { format!("{base}{sep}{}", profile()) }
}

/// Held while the app runs, so the installer and a second launch can tell.
pub fn mutex_name() -> String {
    suffixed(r"Local\Beroris.Zipp.Instance", ".")
}

/// Class of the hidden window that owns the tray icon and takes commands from a second launch.
pub fn window_class() -> String {
    suffixed("Beroris.Zipp.Host", ".")
}

/// Null-terminated UTF-16.
pub fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

pub fn wide_path(p: &std::path::Path) -> Vec<u16> {
    use std::os::windows::ffi::OsStrExt;
    p.as_os_str().encode_wide().chain(std::iter::once(0)).collect()
}

/// UTF-16 up to the first null.
pub fn from_wide(buf: &[u16]) -> String {
    let end = buf.iter().position(|c| *c == 0).unwrap_or(buf.len());
    String::from_utf16_lossy(&buf[..end])
}

/// Copies `s` into a fixed UTF-16 field, cut to fit, always null-terminated.
pub fn fill(dst: &mut [u16], s: &str) {
    let mut n = 0;
    for (d, c) in dst.iter_mut().zip(s.encode_utf16()) {
        *d = c;
        n += 1;
    }
    let end = n.min(dst.len() - 1);
    dst[end] = 0;
}

// ---- Registry --------------------------------------------------------------------------------

/// Windows' build number, such as 26200.
pub fn os_build() -> Option<u32> {
    RegKey::open(HKEY_LOCAL_MACHINE, r"SOFTWARE\Microsoft\Windows NT\CurrentVersion", KEY_READ)?.string("CurrentBuildNumber")?.parse().ok()
}

pub struct RegKey(pub HKEY);

impl Drop for RegKey {
    fn drop(&mut self) {
        unsafe {
            let _ = RegCloseKey(self.0);
        }
    }
}

impl RegKey {
    pub fn open(root: HKEY, path: &str, access: REG_SAM_FLAGS) -> Option<RegKey> {
        let mut key = HKEY::default();
        let p = wide(path);
        let r = unsafe { RegOpenKeyExW(root, PCWSTR(p.as_ptr()), Some(0), access, &mut key) };
        (r == ERROR_SUCCESS).then_some(RegKey(key))
    }

    pub fn create(root: HKEY, path: &str) -> Option<RegKey> {
        let mut key = HKEY::default();
        let p = wide(path);
        let r = unsafe { RegCreateKeyExW(root, PCWSTR(p.as_ptr()), Some(0), PCWSTR::null(), REG_OPTION_NON_VOLATILE, KEY_READ | KEY_WRITE, None, &mut key, None) };
        (r == ERROR_SUCCESS).then_some(RegKey(key))
    }

    fn raw(&self, name: &str) -> Option<(REG_VALUE_TYPE, Vec<u8>)> {
        let n = wide(name);
        let mut ty = REG_VALUE_TYPE::default();
        let mut len = 0u32;
        unsafe {
            if RegQueryValueExW(self.0, PCWSTR(n.as_ptr()), None, Some(&mut ty), None, Some(&mut len)) != ERROR_SUCCESS {
                return None;
            }
            let mut buf = vec![0u8; len as usize + 2];
            if RegQueryValueExW(self.0, PCWSTR(n.as_ptr()), None, Some(&mut ty), Some(buf.as_mut_ptr()), Some(&mut len)) != ERROR_SUCCESS {
                return None;
            }
            buf.truncate(len as usize);
            Some((ty, buf))
        }
    }

    pub fn string(&self, name: &str) -> Option<String> {
        let (ty, b) = self.raw(name)?;
        if ty != REG_SZ && ty != REG_EXPAND_SZ {
            return None;
        }
        let w: Vec<u16> = b.chunks_exact(2).map(|c| u16::from_le_bytes([c[0], c[1]])).collect();
        Some(from_wide(&w))
    }

    pub fn dword(&self, name: &str) -> Option<u32> {
        match self.raw(name)? {
            (REG_DWORD, b) if b.len() >= 4 => Some(u32::from_le_bytes([b[0], b[1], b[2], b[3]])),
            _ => None,
        }
    }

    pub fn set_string(&self, name: &str, value: &str) -> bool {
        let n = wide(name);
        let v = wide(value);
        let bytes = unsafe { std::slice::from_raw_parts(v.as_ptr() as *const u8, v.len() * 2) };
        unsafe { RegSetValueExW(self.0, PCWSTR(n.as_ptr()), None, REG_SZ, Some(bytes)) == ERROR_SUCCESS }
    }

    pub fn delete_value(&self, name: &str) -> bool {
        let n = wide(name);
        let r = unsafe { RegDeleteValueW(self.0, PCWSTR(n.as_ptr())) };
        r == ERROR_SUCCESS || r == windows::Win32::Foundation::ERROR_FILE_NOT_FOUND
    }
}

// ---- Folders and paths -----------------------------------------------------------------------

pub fn known_folder(id: &GUID) -> Option<PathBuf> {
    unsafe {
        let p = SHGetKnownFolderPath(id, KNOWN_FOLDER_FLAG(0), None).ok()?;
        let s = p.to_string().ok();
        windows::Win32::System::Com::CoTaskMemFree(Some(p.0 as *const _));
        s.map(PathBuf::from)
    }
}

/// A copy whose file name contains "portable" keeps its settings beside itself.
pub fn is_portable() -> bool {
    std::env::current_exe().ok().and_then(|exe| exe.file_stem().map(|s| s.to_string_lossy().to_ascii_lowercase())).is_some_and(|stem| stem.contains("portable"))
}

/// Where settings, trusted devices, history and the identity live, created if needed: a
/// "Zipp settings" folder beside a portable copy, otherwise `%APPDATA%\Zipp`.
pub fn data_dir() -> PathBuf {
    let name = suffixed(APP_NAME, " ");
    if is_portable()
        && let Some(beside) = std::env::current_exe().ok().and_then(|exe| exe.parent().map(|p| p.join(format!("{name} settings"))))
        && std::fs::create_dir_all(&beside).is_ok()
    {
        return beside;
    }
    let base = known_folder(&windows::Win32::UI::Shell::FOLDERID_RoamingAppData).unwrap_or_else(std::env::temp_dir);
    let dir = base.join(name);
    let _ = std::fs::create_dir_all(&dir);
    dir
}

pub fn downloads_dir() -> PathBuf {
    known_folder(&windows::Win32::UI::Shell::FOLDERID_Downloads)
        .or_else(|| std::env::var_os("USERPROFILE").map(|p| PathBuf::from(p).join("Downloads")))
        .unwrap_or_else(std::env::temp_dir)
}

pub fn exe_path() -> String {
    std::env::current_exe().map(|p| p.to_string_lossy().into_owned()).unwrap_or_default()
}

/// The PC's name as Windows shows it in Settings → System → About.
pub fn computer_name() -> String {
    use windows::Win32::System::SystemInformation::{ComputerNamePhysicalDnsHostname, GetComputerNameExW};
    let mut buf = [0u16; 256];
    let mut len = buf.len() as u32;
    let ok = unsafe { GetComputerNameExW(ComputerNamePhysicalDnsHostname, Some(windows::core::PWSTR(buf.as_mut_ptr())), &mut len) };
    let name = if ok.is_ok() { String::from_utf16_lossy(&buf[..len as usize]) } else { String::new() };
    if name.trim().is_empty() { "Windows PC".into() } else { name }
}

/// A battery means a laptop or tablet; everything else counts as a desktop.
pub fn device_kind() -> zipp_core::proto::DeviceKind {
    use windows::Win32::System::Power::{GetSystemPowerStatus, SYSTEM_POWER_STATUS};
    use zipp_core::proto::DeviceKind;
    let mut s = SYSTEM_POWER_STATUS::default();
    if unsafe { GetSystemPowerStatus(&mut s) }.is_ok() && s.BatteryFlag != 128 && s.BatteryFlag != 255 { DeviceKind::Laptop } else { DeviceKind::Desktop }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn windows_says_which_build_it_is() {
        assert!(os_build().is_some_and(|build| build >= 10240));
    }

    #[test]
    fn wide_round_trip() {
        let w = wide("Zipp ✓");
        assert_eq!(*w.last().unwrap(), 0);
        assert_eq!(from_wide(&w), "Zipp ✓");
    }

    #[test]
    fn fill_cuts_and_terminates() {
        let mut f = [1u16; 4];
        fill(&mut f, "abcdef");
        assert_eq!(from_wide(&f), "abc");
        fill(&mut f, "x");
        assert_eq!(from_wide(&f), "x");
    }
}
