//! Settings, trusted devices and history, as small JSON files.
//!
//! Every field has a default and unknown fields are ignored, so a damaged or older file never
//! stops the app; at worst a setting falls back to its default. Files are written to a
//! temporary name and then renamed over the old one, so a crash mid-write can't leave half a
//! file.

use crate::identity::DeviceId;
use crate::proto::DeviceKind;
use serde::{Deserialize, Serialize};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};

pub fn now_secs() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0)
}

pub fn load<T: for<'de> Deserialize<'de> + Default>(path: &Path) -> T {
    match std::fs::read(path) {
        Ok(bytes) => serde_json::from_slice(&bytes).unwrap_or_default(),
        Err(_) => T::default(),
    }
}

pub fn save<T: Serialize>(path: &Path, value: &T) -> std::io::Result<()> {
    use std::io::Write;
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    // A temporary name of its own, so two saves of the same file at once can't mix.
    let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let tmp = path.with_extension(format!("{n}.tmp"));
    let written = (|| {
        let mut f = std::fs::File::create(&tmp)?;
        f.write_all(&serde_json::to_vec_pretty(value)?)?;
        // On the disk before it takes the real name: after a power cut the file is the old
        // version or the new one, never an empty one (which would forget your devices).
        f.sync_all()?;
        drop(f);
        // Windows refuses a rename onto a file that another rename (or a virus scanner) has
        // open for a moment. That usually clears within milliseconds, but a busy scanner can
        // take longer: wait a little more each time, up to about a second and a half.
        let mut tries = 0u32;
        loop {
            match std::fs::rename(&tmp, path) {
                Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied && tries < 20 => {
                    std::thread::sleep(std::time::Duration::from_millis((5u64 << tries.min(5)).min(100)));
                    tries += 1;
                }
                r => return r,
            }
        }
    })();
    if written.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    written
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum ReceiveMode {
    /// Any nearby device may ask; you approve each transfer, except from your own devices.
    #[default]
    Everyone,
    /// Only devices marked as your own may send.
    #[serde(alias = "PairedOnly")]
    MineOnly,
    /// Not receiving at all.
    Off,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    /// None means "use the computer's name".
    pub device_name: Option<String>,
    /// None means the user's Downloads folder.
    pub download_dir: Option<PathBuf>,
    pub receive_mode: ReceiveMode,
    /// Announce this device on the network. Hidden devices can still receive from devices that
    /// know their address (your own devices remember it).
    pub visible: bool,
    pub keep_history: bool,
    pub notifications: bool,
    /// On a computer: a card in the corner of the screen with a preview of what arrived.
    pub previews: bool,
    /// Keep receiving in the tray after the window closes.
    pub close_to_tray: bool,
    pub launch_at_login: bool,
    /// Open the folder once a transfer has arrived.
    pub open_when_received: bool,
    /// TCP port to listen on. 0 means the default, falling back to any free port.
    pub port: u16,
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            device_name: None,
            download_dir: None,
            receive_mode: ReceiveMode::Everyone,
            visible: true,
            keep_history: true,
            notifications: true,
            previews: true,
            close_to_tray: true,
            launch_at_login: false,
            open_when_received: false,
            port: 0,
        }
    }
}

impl Settings {
    pub fn clamp(&mut self) {
        if let Some(n) = &self.device_name {
            self.device_name = crate::proto::clean_device_name_opt(n);
        }
        if let Some(d) = &self.download_dir
            && !d.is_absolute()
        {
            self.download_dir = None;
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TrustedDevice {
    pub id: DeviceId,
    pub name: String,
    pub kind: DeviceKind,
    /// When it was marked as one of this person's own devices.
    #[serde(default)]
    pub paired_at: i64,
    /// Where it was last reached, so it can be found when discovery can't see it.
    #[serde(default)]
    pub last_addr: Option<SocketAddr>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct TrustStore {
    #[serde(default)]
    pub devices: Vec<TrustedDevice>,
}

impl TrustStore {
    pub fn get(&self, id: &DeviceId) -> Option<&TrustedDevice> {
        self.devices.iter().find(|d| d.id == *id)
    }
    pub fn get_mut(&mut self, id: &DeviceId) -> Option<&mut TrustedDevice> {
        self.devices.iter_mut().find(|d| d.id == *id)
    }
    pub fn upsert(&mut self, dev: TrustedDevice) {
        match self.get_mut(&dev.id) {
            Some(d) => {
                d.name = dev.name;
                d.kind = dev.kind;
                d.last_addr = dev.last_addr.or(d.last_addr);
            }
            None => self.devices.push(dev),
        }
    }
    pub fn remove(&mut self, id: &DeviceId) -> bool {
        let before = self.devices.len();
        self.devices.retain(|d| d.id != *id);
        before != self.devices.len()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Direction {
    Sent,
    Received,
}

/// One past transfer. It keeps the title ("Photos and 2 more"), not the list of files, so
/// history doesn't become a record of everything that passed through.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct HistoryEntry {
    pub when: i64,
    pub direction: Direction,
    pub peer_name: String,
    pub peer: DeviceId,
    pub title: String,
    pub files: u64,
    pub bytes: u64,
    /// "Done", "Cancelled", "Declined", or what went wrong.
    pub outcome: String,
    pub ok: bool,
    /// Where a received transfer was saved.
    #[serde(default)]
    pub saved_to: Option<PathBuf>,
    /// The names of what it saved there (top-level files and folders), for opening them later.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub items: Vec<String>,
    /// A web page sent or received to be opened, instead of files.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub link: Option<String>,
}

pub const HISTORY_LIMIT: usize = 200;

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct History {
    #[serde(default)]
    pub entries: Vec<HistoryEntry>,
}

impl History {
    pub fn push(&mut self, e: HistoryEntry) {
        self.entries.insert(0, e);
        self.entries.truncate(HISTORY_LIMIT);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn damaged_files_fall_back_to_defaults() {
        let dir = std::env::temp_dir().join(format!("zipp-store-{}", std::process::id()));
        let p = dir.join("settings.json");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(&p, b"{ not json").unwrap();
        assert_eq!(load::<Settings>(&p), Settings::default());
        std::fs::write(&p, br#"{"visible": false, "from_the_future": 3}"#).unwrap();
        let s: Settings = load(&p);
        assert!(!s.visible);
        assert!(s.keep_history);
        let mut s = Settings { device_name: Some("  \u{202e}  ".into()), download_dir: Some("relative".into()), ..Default::default() };
        s.clamp();
        assert_eq!(s.device_name, None);
        assert_eq!(s.download_dir, None);
        save(&p, &s).unwrap();
        assert_eq!(load::<Settings>(&p), s);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn saves_at_the_same_moment_never_mix() {
        let dir = std::env::temp_dir().join(format!("zipp-store-race-{}", std::process::id()));
        let p = dir.join("trusted.json");
        std::thread::scope(|s| {
            for k in 0..8 {
                let p = &p;
                s.spawn(move || {
                    for _ in 0..25 {
                        let name = format!("device {k} {}", "x".repeat(k * 200));
                        save(p, &Settings { device_name: Some(name), ..Default::default() }).unwrap();
                    }
                });
            }
        });
        let raw = std::fs::read(&p).unwrap();
        let s: Settings = serde_json::from_slice(&raw).expect("a whole file, from one save");
        assert!(s.device_name.unwrap().starts_with("device "));
        let leftovers = std::fs::read_dir(&dir).unwrap().filter(|e| e.as_ref().unwrap().file_name().to_string_lossy().ends_with(".tmp")).count();
        assert_eq!(leftovers, 0, "temporary files cleaned up");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn history_is_capped() {
        let mut h = History::default();
        for i in 0..250 {
            h.push(HistoryEntry {
                when: i,
                direction: Direction::Sent,
                peer_name: "x".into(),
                peer: DeviceId([0; 32]),
                title: "t".into(),
                files: 1,
                bytes: 1,
                outcome: "Done".into(),
                ok: true,
                saved_to: None,
                items: Vec::new(),
                link: None,
            });
        }
        assert_eq!(h.entries.len(), HISTORY_LIMIT);
        assert_eq!(h.entries[0].when, 249);
    }
}
