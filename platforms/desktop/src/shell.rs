//! The window's view of macOS and Linux: file pickers, the file manager, the clipboard, the
//! theme and notifications.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use zipp_ui::{CopyResult, NoticeKind, Rgb, Shell};

use crate::os;

pub struct DesktopShell;

impl Shell for DesktopShell {
    fn pick_files(&self, _parent: &slint::Window) -> Vec<PathBuf> {
        rfd::FileDialog::new().set_title("Choose files to send").pick_files().unwrap_or_default()
    }

    fn pick_folder(&self, _parent: &slint::Window, title: &str) -> Option<PathBuf> {
        rfd::FileDialog::new().set_title(title).pick_folder()
    }

    fn clipboard_files(&self, _expect: Option<u32>) -> Result<Vec<PathBuf>, CopyResult> {
        // Files copied in Finder or a Linux file manager arrive as file:// URLs.
        #[cfg(target_os = "macos")]
        let text = os::output(
            "osascript",
            &[
                "-e",
                "try",
                "-e",
                "set out to \"\"",
                "-e",
                "repeat with f in (the clipboard as «class furl» as list)",
                "-e",
                "set out to out & POSIX path of f & linefeed",
                "-e",
                "end repeat",
                "-e",
                "return out",
                "-e",
                "end try",
            ],
        );
        #[cfg(not(target_os = "macos"))]
        let text = os::output("wl-paste", &["--type", "text/uri-list"]).or_else(|| os::output("xclip", &["-selection", "clipboard", "-t", "text/uri-list", "-o"]));
        Ok(text.map(|t| t.lines().filter_map(path_from_line).filter(|p| p.exists()).collect()).unwrap_or_default())
    }

    fn copy_text(&self, text: &str, _expect: Option<u32>) -> CopyResult {
        let tools: &[(&str, &[&str])] =
            if cfg!(target_os = "macos") { &[("pbcopy", &[])] } else { &[("wl-copy", &[]), ("xclip", &["-selection", "clipboard"]), ("xsel", &["--clipboard", "--input"])] };
        for (cmd, args) in tools {
            if let Ok(mut child) = Command::new(cmd).args(*args).stdin(Stdio::piped()).stdout(Stdio::null()).stderr(Stdio::null()).spawn() {
                // Dropped after writing, so the tool sees the end of the text.
                let written = child.stdin.take().is_some_and(|mut input| input.write_all(text.as_bytes()).is_ok());
                // wl-copy and xclip stay running to serve the clipboard; don't wait for them.
                std::thread::spawn(move || child.wait());
                return if written { CopyResult::Copied } else { CopyResult::Failed };
            }
        }
        CopyResult::Failed
    }

    fn reveal(&self, path: &Path) -> bool {
        #[cfg(target_os = "macos")]
        {
            os::spawn("open", &[std::ffi::OsStr::new("-R"), path.as_os_str()])
        }
        #[cfg(not(target_os = "macos"))]
        {
            // The file manager's own "show this item" call, where there is one.
            let uri = format!("array:string:{}", file_uri(path));
            let shown = Command::new("dbus-send")
                .args([
                    "--session",
                    "--print-reply",
                    "--dest=org.freedesktop.FileManager1",
                    "--type=method_call",
                    "/org/freedesktop/FileManager1",
                    "org.freedesktop.FileManager1.ShowItems",
                    &uri,
                    "string:",
                ])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .is_ok_and(|s| s.success());
            shown || {
                let dir = if path.is_dir() { path } else { path.parent().unwrap_or(path) };
                self.open_dir(dir)
            }
        }
    }

    fn open_file(&self, path: &Path) -> bool {
        // Never a program, whoever asks: those are shown in their folder for the person to decide.
        if zipp_ui::runs_as_program(path) || !path.is_file() {
            return self.reveal(path);
        }
        let cmd = if cfg!(target_os = "macos") { "open" } else { "xdg-open" };
        os::spawn(cmd, &[path.as_os_str()])
    }

    fn open_dir(&self, path: &Path) -> bool {
        let cmd = if cfg!(target_os = "macos") { "open" } else { "xdg-open" };
        os::spawn(cmd, &[path.as_os_str()])
    }

    fn system_name(&self) -> String {
        let read = |path: &str| std::fs::read_to_string(path).unwrap_or_default();
        if cfg!(target_os = "macos") {
            zipp_core::report::mac_name(&read("/System/Library/CoreServices/SystemVersion.plist"))
        } else {
            zipp_core::report::linux_name(&read("/etc/os-release"))
        }
    }

    fn open_url(&self, url: &str) {
        // Checked again here: only a web address ever reaches the system, never a file.
        let Some(url) = zipp_core::proto::clean_link(url) else { return };
        let cmd = if cfg!(target_os = "macos") { "open" } else { "xdg-open" };
        os::spawn(cmd, &[std::ffi::OsStr::new(&url)]);
    }

    fn set_launch_at_login(&self, _on: bool) -> Result<(), String> {
        Err("Starting at sign-in isn't available here yet".into())
    }

    fn format_time(&self, unix: i64) -> String {
        let Some(t) = local(unix) else { return String::new() };
        let Some(now) = local(zipp_core::store::now_secs()) else { return String::new() };
        let time = format!("{:02}:{:02}", t.tm_hour, t.tm_min);
        const MONTHS: [&str; 12] = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"];
        let month = MONTHS[t.tm_mon.clamp(0, 11) as usize];
        if t.tm_year == now.tm_year && t.tm_yday == now.tm_yday {
            time
        } else if (t.tm_year == now.tm_year && t.tm_yday + 1 == now.tm_yday) || (t.tm_year + 1 == now.tm_year && now.tm_yday == 0 && t.tm_mon == 11 && t.tm_mday == 31) {
            format!("Yesterday {time}")
        } else if t.tm_year == now.tm_year {
            format!("{} {month}", t.tm_mday)
        } else {
            format!("{} {month} {}", t.tm_mday, t.tm_year + 1900)
        }
    }

    fn system_dark(&self) -> bool {
        #[cfg(target_os = "macos")]
        {
            os::output("defaults", &["read", "-g", "AppleInterfaceStyle"]).is_some_and(|s| s.eq_ignore_ascii_case("dark"))
        }
        #[cfg(not(target_os = "macos"))]
        {
            // GNOME and most desktops that follow it; then the GTK theme's name.
            if let Some(s) = os::output("gsettings", &["get", "org.gnome.desktop.interface", "color-scheme"]) {
                if s.contains("dark") {
                    return true;
                }
                if s.contains("light") {
                    return false;
                }
            }
            os::output("gsettings", &["get", "org.gnome.desktop.interface", "gtk-theme"]).is_some_and(|s| s.to_lowercase().contains("dark"))
        }
    }

    fn animations(&self) -> bool {
        #[cfg(target_os = "macos")]
        {
            os::output("defaults", &["read", "com.apple.universalaccess", "reduceMotion"]).is_none_or(|s| s != "1")
        }
        #[cfg(not(target_os = "macos"))]
        {
            os::output("gsettings", &["get", "org.gnome.desktop.interface", "enable-animations"]).is_none_or(|s| s != "false")
        }
    }

    fn style_window(&self, _window: &slint::Window, _dark: bool, _background: Rgb) {}

    fn bring_to_front(&self, window: &slint::Window) {
        use slint::winit_030::WinitWindowAccessor;
        window.with_winit_window(|w| {
            w.set_minimized(false);
            w.focus_window();
        });
    }

    fn notify(&self, title: &str, body: &str, _kind: NoticeKind) {
        let (title, body) = (title.to_owned(), body.to_owned());
        // Talking to the notification service can take a moment; never on the UI thread.
        std::thread::spawn(move || {
            #[cfg(target_os = "macos")]
            let _ = notify_rust::set_application("com.beroris.zipp");
            let _ = notify_rust::Notification::new().appname(os::APP_NAME).summary(&title).body(&body).show();
        });
    }

    fn quit(&self) {
        let _ = slint::quit_event_loop();
    }

    fn has_tray(&self) -> bool {
        false
    }
}

fn local(unix: i64) -> Option<libc::tm> {
    let t = unix as libc::time_t;
    let mut out: libc::tm = unsafe { std::mem::zeroed() };
    (!unsafe { libc::localtime_r(&t, &mut out) }.is_null()).then_some(out)
}

/// A line of a URI list (or a plain path) as a path.
fn path_from_line(line: &str) -> Option<PathBuf> {
    let line = line.trim();
    if line.is_empty() || line.starts_with('#') {
        return None;
    }
    let Some(rest) = line.strip_prefix("file://") else { return line.starts_with('/').then(|| PathBuf::from(line)) };
    // Skip the host part ("file://localhost/x" or "file:///x").
    let path = &rest[rest.find('/')?..];
    let mut bytes = Vec::with_capacity(path.len());
    let raw = path.as_bytes();
    let mut i = 0;
    while i < raw.len() {
        if raw[i] == b'%'
            && i + 2 < raw.len()
            && let Some(b) = std::str::from_utf8(&raw[i + 1..i + 3]).ok().and_then(|h| u8::from_str_radix(h, 16).ok())
        {
            bytes.push(b);
            i += 3;
        } else {
            bytes.push(raw[i]);
            i += 1;
        }
    }
    use std::os::unix::ffi::OsStringExt;
    Some(PathBuf::from(std::ffi::OsString::from_vec(bytes)))
}

#[cfg_attr(target_os = "macos", allow(dead_code))]
fn file_uri(path: &Path) -> String {
    use std::os::unix::ffi::OsStrExt;
    let mut s = String::from("file://");
    for &b in path.as_os_str().as_bytes() {
        if b.is_ascii_alphanumeric() || b"/-_.~".contains(&b) {
            s.push(b as char);
        } else {
            s.push_str(&format!("%{b:02X}"));
        }
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uri_lists_become_paths() {
        assert_eq!(path_from_line("file:///home/a/My%20File.txt"), Some(PathBuf::from("/home/a/My File.txt")));
        assert_eq!(path_from_line("file://localhost/tmp/x"), Some(PathBuf::from("/tmp/x")));
        assert_eq!(path_from_line("/plain/path"), Some(PathBuf::from("/plain/path")));
        assert_eq!(path_from_line("# comment"), None);
        let p = Path::new("/tmp/a b/ü.txt");
        assert_eq!(path_from_line(&file_uri(p)).as_deref(), Some(p));
    }
}
